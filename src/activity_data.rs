//! Bounded, read-only local activity history. Records are evidence of logged activity,
//! not an assertion that an agent is live or that a task succeeded.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

const READ_LIMIT: usize = 1024 * 1024;
const FILE_LIMIT: usize = 2048;
const EVENT_LIMIT: usize = 25_000;
const WALK_LIMIT: usize = 65_536;

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Event {
    pub key: String,
    pub at: String,
    pub agent: String,
    pub session: String,
    pub project: String,
    pub kind: String,
    pub text: String,
    pub source: String,
    /// The session that delegated this one, for a subagent's records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The file a tool call was given, whole: `text` is cut to 240 characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Model name reported by the harness, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Token count reported for the turn/message, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

/// A file path as recorded, without controls, capped at 1,024 characters.
fn clean_path(s: &str) -> Option<String> {
    let path: String = s
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !invisible(*c))
        .take(1024)
        .collect();
    (!path.is_empty()).then_some(path)
}

/// The file a tool call names, when it names one.
fn tool_path(input: &Value) -> Option<String> {
    ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|key| input[*key].as_str())
        .and_then(clean_path)
}

/// The file a Codex call names: a patch's `File:` line or a path argument.
fn codex_path(payload: &Value) -> Option<String> {
    if let Some(code) = payload["input"].as_str() {
        return code
            .split_once("File: ")
            .and_then(|(_, rest)| clean_path(rest.lines().next().unwrap_or("")));
    }
    payload["arguments"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|arguments| tool_path(&arguments))
}

/// Directional formatting and invisible text carriers.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
        '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// Strip terminal controls, directional formatting and invisible text carriers.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !invisible(*c))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
// Archive identities are production u32 values; transcripts also use string IDs.
fn identifier(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
}
fn fallback<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.is_empty() {
        b
    } else {
        a
    }
}
fn stamp(v: &Value) -> Option<String> {
    let dt = if let Some(s) = v.as_str() {
        DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc)
    } else {
        let n = v.as_f64()?;
        if !n.is_finite() {
            return None;
        }
        let ms = if n.abs() > 1e11 { n } else { n * 1000.0 };
        if ms < i64::MIN as f64 || ms >= i64::MAX as f64 {
            return None;
        }
        DateTime::from_timestamp_millis(ms as i64)?
    };
    Some(dt.to_rfc3339_opts(SecondsFormat::Millis, true))
}
fn digest(s: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())
}
#[derive(Clone)]
struct Source {
    path: PathBuf,
    family: &'static str,
    profile: String,
    modified: SystemTime,
}
#[derive(Default)]
struct Context {
    session: String,
    project: String,
    model: String,
    last_usage_msg: String,
}
struct State {
    identity: (u64, u64),
    offset: u64,
    checkpoint: Vec<u8>,
    prefix: Vec<u8>,
    context: Context,
    drop_line: bool,
    pending: bool,
}
#[cfg(unix)]
fn identity(m: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}
#[cfg(not(unix))]
fn identity(m: &fs::Metadata) -> (u64, u64) {
    (
        m.created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64),
        0,
    )
}
/// The most telling argument of a tool call: the file, command or query it
/// was given. Only the first 240 cleaned characters are ever kept.
fn tool_detail(input: &Value) -> String {
    for key in [
        "file_path",
        "Path",
        "command",
        "CommandLine",
        "cmd",
        "pattern",
        "query",
        "url",
        "path",
        "skill",
        "description",
        "prompt",
        "Prompt",
    ] {
        match &input[key] {
            // A multi-line script is known by its first line.
            Value::String(s) if !s.trim().is_empty() => {
                return s.trim().lines().next().unwrap_or_default().to_owned()
            }
            Value::Array(parts) if !parts.is_empty() => {
                return parts
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            _ => {}
        }
    }
    // Messaging / delegation tools (e.g. SendMessage): surface recipient and topic.
    let target = ["to", "recipient", "Recipient", "target", "subagent_type"]
        .iter()
        .find_map(|k| input[*k].as_str().map(str::trim).filter(|s| !s.is_empty()));
    let body = [
        "summary", "subject", "message", "Message", "content", "text",
    ]
    .iter()
    .find_map(|k| {
        input[*k]
            .as_str()
            .and_then(|s| s.trim().lines().next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    match (target, body) {
        (Some(to), Some(msg)) => format!("→ {to}: {msg}"),
        (Some(to), None) => format!("→ {to}"),
        (None, Some(msg)) => msg.to_owned(),
        (None, None) => String::new(),
    }
}

/// Strip noisy leading `cd <dir> &&` / `cd <dir>;` boilerplate from shell tool
/// summaries for compact callout and strip display, while keeping the raw
/// command intact in `Event::text` and the detail view.
pub fn compact_action(text: &str) -> String {
    let Some((tool, rest)) = text.split_once(' ') else {
        return text.to_owned();
    };
    let lower = tool.to_ascii_lowercase();
    if !["bash", "exec_command", "shell", "run_command"].contains(&lower.as_str()) {
        return text.to_owned();
    }
    let mut cmd = rest.trim();
    for _ in 0..3 {
        if !cmd.starts_with("cd ") {
            break;
        }
        let next = cmd
            .find(" && ")
            .map(|i| &cmd[i + 4..])
            .or_else(|| cmd.find("; ").map(|i| &cmd[i + 2..]));
        match next.map(str::trim).filter(|s| !s.is_empty()) {
            Some(after) => cmd = after,
            None => break,
        }
    }
    format!("{tool} {cmd}")
}

/// Shorten a raw model ID for compact UI display (e.g. `claude-opus-4-5-20251101` -> `opus-4-5`).
pub fn short_model(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("claude-").unwrap_or(s);
    // Drop trailing 8-digit date stamp such as `-20251101`.
    let trimmed = match s.rsplit_once('-') {
        Some((head, tail)) if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => s,
    };
    clean(trimmed).chars().take(24).collect()
}

/// Format a token total concisely (`1.2M`, `42k`, `850`).
pub(crate) fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M tok", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k tok", n as f64 / 1_000.0)
    } else {
        format!("{n} tok")
    }
}

/// First line of the first quoted string in a snippet of code, with its
/// escapes decoded: a JavaScript `"cd x\nls"` gives `cd x`.
fn first_literal(code: &str) -> String {
    let Some(start) = code.find(['"', '\'', '`']) else {
        return String::new();
    };
    let quote = code[start..].chars().next().unwrap_or('"');
    let mut out = String::new();
    let mut chars = code[start + 1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'r') | None => break,
                Some('t') => out.push(' '),
                Some(other) => out.push(other),
            },
            '\n' => break,
            c if c == quote => break,
            c => out.push(c),
        }
    }
    out
}

/// Name and main argument of a Codex tool call. Codex wraps most calls in an
/// `exec` script such as `tools.exec_command({cmd:"cargo test"})`; report the
/// tool called inside it and what it was given, rather than just "exec".
fn codex_call(payload: &Value) -> String {
    let name = fallback(string(&payload["name"]), "tool");
    if let Some(code) = payload["input"].as_str() {
        if name == "apply_patch" {
            let file = code
                .split_once("File: ")
                .map_or("", |(_, rest)| rest.lines().next().unwrap_or(""));
            return format!("apply_patch {file}");
        }
        let inner = code.split_once("tools.").and_then(|(_, rest)| {
            let end = rest.find('(')?;
            let tool = &rest[..end];
            let valid = !tool.is_empty() && tool.chars().all(|c| c.is_alphanumeric() || c == '_');
            valid.then(|| format!("{tool} {}", first_literal(&rest[end..])))
        });
        return inner.unwrap_or_else(|| format!("{name} {code}"));
    }
    let arguments = payload["arguments"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    format!("{name} {}", tool_detail(&arguments))
}

fn normalise(row: &Value, source: &Source, ctx: &mut Context) -> Vec<Event> {
    if !row.is_object() {
        return vec![];
    }
    let payload = &row["payload"];
    if source.family == "codex" && row["type"] == "session_meta" {
        ctx.session = string(&payload["id"]).to_owned();
        ctx.project = string(&payload["cwd"]).to_owned();
        if let Some(m) = payload["model"].as_str().filter(|s| !s.is_empty()) {
            ctx.model = short_model(m);
        }
    }
    if source.family == "codex" && row["type"] == "turn_context" {
        if let Some(m) = payload["model"].as_str().filter(|s| !s.is_empty()) {
            ctx.model = short_model(m);
        }
    }
    if source.family == "claude" {
        if let Some(m) = row["message"]["model"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.starts_with('<'))
        {
            ctx.model = short_model(m);
        }
    }
    if let Some(cwd) = row["cwd"].as_str() {
        ctx.project = cwd.to_owned();
    }
    let Some(at) = stamp(&row["timestamp"]).or_else(|| stamp(&row["created_at"])) else {
        return vec![];
    };
    let stem = source
        .path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let mut session = fallback(string(&row["sessionId"]), fallback(&ctx.session, &stem)).to_owned();
    let mut project = fallback(&ctx.project, "?").to_owned();
    let mut agent = format!(
        "{}{}",
        source.family,
        if source.profile.is_empty() {
            String::new()
        } else {
            format!(":{}", source.profile)
        }
    );
    let id = fallback(
        string(&row["uuid"]),
        fallback(
            &row["step_index"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_default(),
            &digest(&row.to_string()),
        ),
    )
    .to_owned();
    let mut found: Vec<(String, &str, String)> = vec![];
    // File paths of tool calls, by the key of the record that names them.
    let mut paths: HashMap<String, String> = HashMap::new();
    let mut row_tokens: Option<u64> = None;
    // A Claude subagent's transcript carries its parent's session ID, so the
    // child is told apart by its agent ID and keeps the parent as a link.
    let mut parent = None;
    if source.family == "claude" && row["isSidechain"] == true {
        if let Some(child) = row["agentId"].as_str().filter(|id| !id.is_empty()) {
            parent = Some(clean(&session));
            session = format!("{session}/{child}");
        }
    }
    match source.family {
        "archive" => {
            let meta = &row["metadata"];
            let actor = identifier(&row["source_agent_id"]);
            agent = format!("archive:{}", actor.as_deref().unwrap_or("unknown"));
            session = identifier(&row["handoff_id"])
                .or_else(|| identifier(&meta["session_id"]))
                .unwrap_or_else(|| {
                    if actor.is_some() {
                        agent.clone()
                    } else {
                        // Missing identities must not merge unrelated archive files into one session.
                        format!("unattributed:{}", digest(&source.path.to_string_lossy()))
                    }
                });
            project = fallback(
                string(&meta["project"]),
                fallback(string(&meta["cwd"]), "shared events"),
            )
            .to_owned();
            let failure = !string(&row["failure_mode"]).is_empty()
                || row["outcome"] == "failure"
                || meta["outcome"] == "failure";
            let text = fallback(
                string(&meta["action"]),
                fallback(
                    string(&meta["summary"]),
                    fallback(
                        string(&meta["kind"]),
                        fallback(string(&row["type"]), "recorded event"),
                    ),
                ),
            );
            // Include outcome/time, so a failure does not hide behind a prior step ID.
            found.push((
                format!("{}:{}:{}", string(&meta["step_id"]), at, id),
                if failure { "failure" } else { "event" },
                text.to_owned(),
            ));
        }
        "claude" => {
            if row["type"] == "assistant" {
                let msg_id = string(&row["message"]["id"]);
                let usage = &row["message"]["usage"];
                if usage.is_object() && (msg_id.is_empty() || msg_id != ctx.last_usage_msg) {
                    let total = usage["input_tokens"].as_u64().unwrap_or(0)
                        + usage["output_tokens"].as_u64().unwrap_or(0)
                        + usage["cache_creation_input_tokens"].as_u64().unwrap_or(0)
                        + usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                    if total > 0 {
                        row_tokens = Some(total);
                        if !msg_id.is_empty() {
                            ctx.last_usage_msg = msg_id.to_owned();
                        }
                    }
                }
            }
            let content = &row["message"]["content"];
            let blocks = content.as_array().map(Vec::as_slice).unwrap_or(&[]);
            let texts: Vec<&str> = if let Some(s) = content.as_str() {
                vec![s]
            } else {
                blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect()
            };
            if row["type"] == "user"
                && row["isMeta"] != true
                && !texts.is_empty()
                && !blocks.iter().any(|b| b["type"] == "tool_result")
            {
                found.push((
                    format!("prompt:{}", fallback(string(&row["promptId"]), &id)),
                    "prompt",
                    texts.join(" "),
                ));
            }
            for (i, b) in blocks.iter().enumerate() {
                if b["type"] == "tool_use" {
                    let key = fallback(string(&b["id"]), &format!("{id}:{i}")).to_owned();
                    if let Some(path) = tool_path(&b["input"]) {
                        paths.insert(key.clone(), path);
                    }
                    found.push((
                        key,
                        "tool",
                        format!(
                            "{} {}",
                            fallback(string(&b["name"]), "tool"),
                            tool_detail(&b["input"])
                        ),
                    ));
                } else if b["type"] == "tool_result" && b["is_error"] == true {
                    found.push((
                        format!(
                            "{}:error",
                            fallback(string(&b["tool_use_id"]), &format!("{id}:{i}"))
                        ),
                        "failure",
                        "Tool reported an error".into(),
                    ));
                }
            }
            if let Some(sha) = row["toolUseResult"]["gitOperation"]["commit"]["sha"].as_str() {
                found.push((
                    format!("commit:{sha}"),
                    "receipt",
                    format!("Recorded commit {sha}"),
                ));
            }
        }
        "codex" => match (string(&row["type"]), string(&payload["type"])) {
            ("event_msg", "user_message") => {
                if let Some(s) = payload["message"].as_str() {
                    found.push((id, "prompt", s.to_owned()));
                }
            }
            ("event_msg", "token_count") => {
                if let Some(total) = payload["info"]["last_token_usage"]["total_tokens"]
                    .as_u64()
                    .filter(|&n| n > 0)
                {
                    row_tokens = Some(total);
                }
            }
            ("event_msg", kind @ ("task_complete" | "task_started" | "turn_aborted")) => found
                .push((
                    id,
                    if kind == "turn_aborted" {
                        "failure"
                    } else {
                        "event"
                    },
                    format!("Recorded {}", kind.replace('_', " ")),
                )),
            ("response_item", "function_call" | "custom_tool_call") => {
                let key = fallback(string(&payload["call_id"]), &id).to_owned();
                if let Some(path) = codex_path(payload) {
                    paths.insert(key.clone(), path);
                }
                found.push((key, "tool", codex_call(payload)));
            }
            _ => {}
        },
        "agy" => {
            // Antigravity CLI transcript: ~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl
            if let Some(conv) = source
                .path
                .ancestors()
                .nth(3)
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
            {
                session = conv.to_owned();
            }
            if project == "?" {
                project = "antigravity".to_owned();
            }
            match string(&row["type"]) {
                "USER_INPUT" => {
                    let text = string(&row["content"]);
                    if !text.is_empty() {
                        found.push((format!("prompt:{id}"), "prompt", text.to_owned()));
                    }
                }
                "PLANNER_RESPONSE" => {
                    if row["status"] == "ERROR" {
                        found.push((format!("{id}:error"), "failure", "Planner error".into()));
                    }
                    if let Some(calls) = row["tool_calls"].as_array() {
                        for (i, tc) in calls.iter().enumerate() {
                            let name = fallback(string(&tc["name"]), "tool");
                            let args = &tc["arguments"];
                            let key = format!("{id}:{i}");
                            if let Some(path) = ["Path", "file_path", "path"]
                                .iter()
                                .find_map(|k| args[*k].as_str())
                                .and_then(clean_path)
                            {
                                // Infer project from workspace paths when present.
                                if let Some(rest) = path.split_once("/workspace/") {
                                    if let Some(proj) =
                                        rest.1.split('/').next().filter(|s| !s.is_empty())
                                    {
                                        ctx.project = format!("/workspace/{proj}");
                                        project = ctx.project.clone();
                                    }
                                }
                                paths.insert(key.clone(), path);
                            }
                            found.push((key, "tool", format!("{name} {}", tool_detail(args))));
                        }
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    let model = (!ctx.model.is_empty()).then(|| ctx.model.clone());
    found
        .into_iter()
        .enumerate()
        .map(|(idx, (key, kind, text))| Event {
            path: paths.remove(&key),
            parent: parent.clone(),
            model: model.clone(),
            tokens: if idx == 0 { row_tokens } else { None },
            key: format!("{}:{}:{}:{}", source.family, source.profile, session, key),
            at: at.clone(),
            agent: clean(&agent),
            session: clean(&session),
            project: clean(&project),
            kind: kind.into(),
            text: clean(&text),
            source: clean(&source.path.to_string_lossy()),
        })
        .collect()
}

/// Incremental local collector; no network access or model calls.
pub struct Collector {
    home: PathBuf,
    workspace: PathBuf,
    archive: PathBuf,
    files: Vec<Source>,
    states: HashMap<PathBuf, State>,
    events: HashMap<String, Event>,
    environment_roots: Vec<(&'static str, PathBuf)>,
    next_scan: Instant,
    cursor: usize,
    omitted: usize,
    errors: u64,
    limited: bool,
}
impl Collector {
    pub fn new(home: PathBuf, workspace: PathBuf, archive: PathBuf) -> Self {
        Self {
            home,
            workspace,
            archive,
            files: vec![],
            states: HashMap::new(),
            events: HashMap::new(),
            environment_roots: vec![],
            next_scan: Instant::now(),
            cursor: 0,
            omitted: 0,
            errors: 0,
            limited: false,
        }
    }
    /// Include explicit CLI profile environment roots in addition to the supplied home.
    pub fn with_env_roots(mut self) -> Self {
        self.environment_roots = [("CLAUDE_CONFIG_DIR", "claude"), ("CODEX_HOME", "codex")]
            .into_iter()
            .filter_map(|(var, family)| std::env::var_os(var).map(|p| (family, PathBuf::from(p))))
            .collect();
        self
    }
    fn discover(&mut self) {
        let mut roots = vec![
            ("claude", String::new(), self.home.join(".claude/projects")),
            ("codex", String::new(), self.home.join(".codex/sessions")),
            (
                "agy",
                String::new(),
                self.home.join(".gemini/antigravity-cli/brain"),
            ),
        ];
        for (family, root) in &self.environment_roots {
            roots.push((
                *family,
                String::new(),
                root.join(if *family == "claude" {
                    "projects"
                } else {
                    "sessions"
                }),
            ));
        }
        if let Ok(profiles) = fs::read_dir(self.workspace.join("profiles")) {
            for profile in profiles.take(256).flatten() {
                let name = profile.file_name().to_string_lossy().into_owned();
                for (family, sub) in [("claude", ".claude/projects"), ("codex", ".codex/sessions")]
                {
                    roots.push((family, name.clone(), profile.path().join(sub)));
                }
            }
        }
        roots.push(("archive", String::new(), self.archive.clone()));
        let mut seen = HashSet::new();
        let mut candidates = vec![];
        let mut walked = 0;
        for (family, profile, root) in roots {
            if !root.exists() {
                continue;
            }
            // Resolve root symlinks (profile configs often are links), never recurse through child links.
            let root = fs::canonicalize(&root).unwrap_or(root);
            for entry in WalkDir::new(root)
                .max_depth(if family == "archive" { 1 } else { 12 })
                .follow_links(false)
            {
                walked += 1;
                if walked > WALK_LIMIT {
                    self.limited = true;
                    break;
                }
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => {
                        self.errors += 1;
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy();
                let accepted = if family == "archive" {
                    name == "events.jsonl"
                        || name
                            .strip_prefix("events.jsonl.")
                            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                } else if family == "claude" {
                    name.ends_with(".jsonl")
                        && (entry.depth() == 2
                            || (entry.depth() == 4
                                && entry
                                    .path()
                                    .parent()
                                    .and_then(|p| p.file_name())
                                    .is_some_and(|p| p == "subagents")))
                } else if family == "agy" {
                    name == "transcript.jsonl"
                        && entry.depth() == 4
                        && entry
                            .path()
                            .parent()
                            .and_then(|p| p.file_name())
                            .is_some_and(|p| p == "logs")
                } else {
                    name.ends_with(".jsonl")
                };
                if !accepted {
                    continue;
                }
                let path = entry.path().to_path_buf();
                if !seen.insert(path.clone()) {
                    continue;
                }
                match entry.metadata() {
                    Ok(m) => candidates.push(Source {
                        path,
                        family,
                        profile: profile.clone(),
                        modified: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    }),
                    Err(_) => self.errors += 1,
                }
            }
            if walked > WALK_LIMIT {
                break;
            }
        }
        candidates.sort_by(|a, b| b.modified.cmp(&a.modified).then(a.path.cmp(&b.path)));
        self.omitted = candidates.len().saturating_sub(FILE_LIMIT);
        candidates.truncate(FILE_LIMIT);
        let live: HashSet<_> = candidates.iter().map(|s| &s.path).collect();
        self.states.retain(|p, _| live.contains(p));
        self.files = candidates;
        self.next_scan = Instant::now() + Duration::from_secs(30);
    }
    pub fn poll(&mut self) {
        if Instant::now() >= self.next_scan {
            self.discover();
        }
        let mut budget = 8 * READ_LIMIT;
        let count = self.files.len();
        if count == 0 {
            return;
        }
        // Phase 1: always service the hottest (most recently modified) files first
        // so active sessions are never starved behind hundreds of older transcripts.
        let hot = count.min(64);
        for i in 0..hot {
            if budget < READ_LIMIT {
                break;
            }
            let source = self.files[i].clone();
            match self.read_source(&source) {
                Ok(used) => budget = budget.saturating_sub(used),
                Err(_) => {
                    budget = budget.saturating_sub(READ_LIMIT);
                    self.errors += 1;
                }
            }
        }
        // Phase 2: backfill older files round-robin with any remaining budget.
        let cold = count - hot;
        if cold > 0 {
            // Once the event cap is full, skip ancient files whose mtime predates
            // the oldest retained event (their records would be evicted immediately).
            let oldest_kept = if self.events.len() >= EVENT_LIMIT {
                self.events
                    .values()
                    .filter_map(|e| DateTime::parse_from_rfc3339(&e.at).ok())
                    .map(SystemTime::from)
                    .min()
            } else {
                None
            };
            for _ in 0..cold {
                if budget < READ_LIMIT {
                    break;
                }
                let idx = hot + (self.cursor % cold);
                self.cursor = (self.cursor + 1) % cold;
                let source = self.files[idx].clone();
                if oldest_kept.is_some_and(|cut| source.modified < cut) {
                    continue;
                }
                match self.read_source(&source) {
                    Ok(used) => budget = budget.saturating_sub(used),
                    Err(_) => {
                        budget = budget.saturating_sub(READ_LIMIT);
                        self.errors += 1;
                    }
                }
            }
        }
        if self.events.len() > EVENT_LIMIT {
            let mut keys: Vec<_> = self
                .events
                .values()
                .map(|e| (e.at.clone(), e.key.clone()))
                .collect();
            keys.sort();
            for (_, key) in keys.iter().take(keys.len() - EVENT_LIMIT) {
                self.events.remove(key);
            }
            self.limited = true;
        }
    }
    fn read_source(&mut self, source: &Source) -> std::io::Result<usize> {
        let mut file = File::open(&source.path)?;
        let meta = file.metadata()?;
        let mut used = 0;
        let mut reset = self
            .states
            .get(&source.path)
            .is_none_or(|s| s.identity != identity(&meta) || meta.len() < s.offset);
        if let Some(state) = self.states.get(&source.path).filter(|_| !reset) {
            file.seek(SeekFrom::Start(0))?;
            let mut prefix = vec![0; state.prefix.len()];
            file.read_exact(&mut prefix)?;
            used += prefix.len();
            reset = prefix != state.prefix;
            if !state.checkpoint.is_empty() {
                file.seek(SeekFrom::Start(
                    state.offset - state.checkpoint.len() as u64,
                ))?;
                let mut check = vec![0; state.checkpoint.len()];
                file.read_exact(&mut check)?;
                used += check.len();
                reset |= check != state.checkpoint;
            }
        }
        if reset {
            let mut context = Context::default();
            file.seek(SeekFrom::Start(0))?;
            let mut prefix = vec![0; (meta.len() as usize).min(128)];
            file.read_exact(&mut prefix)?;
            used += prefix.len();
            // Recover Codex session metadata even when only the recent tail is loaded.
            if source.family == "codex" {
                file.seek(SeekFrom::Start(0))?;
                let mut head = vec![0; (meta.len() as usize).min(65536)];
                let n = file.read(&mut head)?;
                used += n;
                if let Some(end) = head[..n].iter().position(|b| *b == b'\n') {
                    if let Ok(row) = serde_json::from_slice(&head[..end]) {
                        normalise(&row, source, &mut context);
                    }
                }
            }
            let offset = meta.len().saturating_sub((READ_LIMIT - used - 64) as u64);
            self.limited |= offset > 0;
            self.states.insert(
                source.path.clone(),
                State {
                    identity: identity(&meta),
                    offset,
                    checkpoint: vec![],
                    prefix,
                    context,
                    drop_line: offset > 0,
                    pending: true,
                },
            );
        }
        let state = self
            .states
            .get_mut(&source.path)
            .expect("state initialized");
        file.seek(SeekFrom::Start(state.offset))?;
        let capacity = READ_LIMIT - used - 64;
        let mut raw = vec![0; capacity.min(meta.len().saturating_sub(state.offset) as usize)];
        let n = file.read(&mut raw)?;
        raw.truncate(n);
        used += n;
        let end = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if end > 0 {
            for line in raw[..end].split_inclusive(|b| *b == b'\n') {
                if state.drop_line {
                    state.drop_line = false;
                    continue;
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                match serde_json::from_slice::<Value>(line) {
                    Ok(row) if row.is_object() => {
                        for event in normalise(&row, source, &mut state.context) {
                            self.events.entry(event.key.clone()).or_insert(event);
                        }
                    }
                    _ => self.errors += 1,
                }
            }
            state.offset += end as u64;
        } else if n == capacity {
            state.offset += n as u64;
            state.drop_line = true;
            self.limited = true;
        }
        state.pending = state.offset < meta.len();
        let checkpoint_len = (state.offset as usize).min(64);
        state.checkpoint.resize(checkpoint_len, 0);
        file.seek(SeekFrom::Start(state.offset - checkpoint_len as u64))?;
        file.read_exact(&mut state.checkpoint)?;
        used += checkpoint_len;
        Ok(used)
    }
    /// Newest first, with deterministic tie ordering.
    pub fn rows(&self) -> Vec<Event> {
        let mut rows: Vec<_> = self.events.values().cloned().collect();
        rows.sort_by(|a, b| b.at.cmp(&a.at).then(a.key.cmp(&b.key)));
        rows
    }
    /// Tracked files with bytes not yet read.
    pub fn pending(&self) -> usize {
        self.files
            .iter()
            .filter(|source| self.states.get(&source.path).is_none_or(|s| s.pending))
            .count()
    }
    pub fn coverage(&self) -> String {
        let families: BTreeSet<_> = self.files.iter().map(|s| s.family).collect();
        let pending = self.pending();
        format!(
            "Sources: {} | {} files | {} records | {} files pending | {} files omitted | {} read/parse errors{}",
            if families.is_empty() {
                "none found".to_owned()
            } else {
                families.into_iter().collect::<Vec<_>>().join(", ")
            },
            self.files.len(),
            self.events.len(),
            pending,
            self.omitted,
            self.errors,
            if self.limited {
                " | history limited"
            } else {
                ""
            }
        )
    }
}

/// Synthetic fixtures for a display demo; never mixed with observed records.
/// Seven sessions across four projects: three recording now, one that ended on
/// an error, and three idle, each a run of prompts followed by tool calls.
pub fn demo_events() -> Vec<Event> {
    // (agent, session, project, minutes since its last record, turns, ending)
    // A session named `parent/child` is a subagent of `parent`. The last two
    // sessions are a day old, and the session ending in a failure repeats one
    // failing command, so every derived view has something to show.
    let sessions = [
        (
            "codex",
            "01a1dc07-demo",
            "/workspace/VisionFlow",
            0,
            7,
            "tool",
        ),
        (
            "claude",
            "93bc1f6c-demo",
            "/workspace/systemscape",
            0,
            4,
            "tool",
        ),
        (
            "claude",
            "a3f09e11-demo",
            "/workspace/agentbox",
            1,
            6,
            "receipt",
        ),
        (
            "codex",
            "77e385bc-demo",
            "/workspace/VisionFlow",
            4,
            3,
            "failure",
        ),
        (
            "claude",
            "9c2d4410-demo",
            "/workspace/agentbox",
            14,
            5,
            "receipt",
        ),
        (
            "archive:tester",
            "handoff-17",
            "/workspace/agentbox",
            42,
            2,
            "event",
        ),
        (
            "claude",
            "5be0c7aa-demo",
            "/workspace/dreamlab-cumbria",
            95,
            3,
            "receipt",
        ),
        (
            "claude",
            "93bc1f6c-demo/7d1e0c55",
            "/workspace/systemscape",
            0,
            2,
            "tool",
        ),
        (
            "claude",
            "e41b77d0-demo",
            "/workspace/systemscape",
            1570,
            5,
            "receipt",
        ),
        (
            "codex",
            "c8a2f3b9-demo",
            "/workspace/VisionFlow",
            1640,
            4,
            "event",
        ),
    ];
    let prompts = [
        "Inspect agent activity history",
        "Why is the nightly build red?",
        "Add a flat detail view",
        "Split the GPU channels per card",
        "Tidy the docs and commit",
        "Find where sessions are grouped",
        "Run the smoke test again",
    ];
    let tools = [
        "Read src/activity.rs",
        "Grep fn render",
        "Bash cargo test --locked",
        "Edit src/activity.rs",
        "exec_command cargo clippy --all-targets",
        "Read README.md",
        "mcp__claude-flow__memory_search current focus",
        "Edit src/pixels.rs",
        "Bash git status --short",
        "WebSearch half-block terminal rendering",
        "Agent review the diff",
        "apply_patch src/telemetry.rs",
        "Write docs/ACTIVITY.md",
        "Bash python3 scripts/terminal-smoke.py",
    ];
    let now = Utc::now();
    let mut events = Vec::new();
    for (s, (agent, session, project, idle_minutes, turns, ending)) in sessions.iter().enumerate() {
        // Build the session newest first, stepping back a few seconds per record.
        let mut back =
            chrono::Duration::minutes(*idle_minutes) + chrono::Duration::seconds(3 + 9 * s as i64);
        let mut push = |kind: &str, text: String, back: &mut chrono::Duration| {
            let model = if agent.starts_with("claude") {
                Some("opus-4-5".into())
            } else if agent.starts_with("codex") {
                Some("gpt-5.3-codex".into())
            } else {
                None
            };
            events.push(Event {
                key: format!("demo:{s}:{}", back.num_seconds()),
                at: (now - *back).to_rfc3339_opts(SecondsFormat::Millis, true),
                agent: (*agent).into(),
                session: (*session).into(),
                project: (*project).into(),
                kind: kind.into(),
                parent: session.split_once('/').map(|(parent, _)| parent.into()),
                path: ["Read ", "Edit ", "Write ", "apply_patch "]
                    .iter()
                    .find_map(|tool| text.strip_prefix(tool))
                    .map(|file| format!("{project}/{file}")),
                model,
                tokens: (kind == "tool")
                    .then_some(1_800 + ((s * 733 + events.len() * 419) % 4_500) as u64),
                text,
                source: "synthetic demo".into(),
            });
            *back += chrono::Duration::seconds(17 + (events.len() as i64 * 7) % 40);
        };
        match *ending {
            "failure" => {
                push("failure", "Recorded turn aborted".into(), &mut back);
                for _ in 0..3 {
                    push("failure", "Tool reported an error".into(), &mut back);
                    push("tool", "Bash cargo test --locked".into(), &mut back);
                }
            }
            "receipt" => push(
                "receipt",
                format!("Recorded commit {s}c0ffee (demo)"),
                &mut back,
            ),
            "event" => push("event", "Recorded task complete".into(), &mut back),
            _ => {}
        }
        for turn in 0..*turns {
            for call in 0..(3 + (turn * 5 + s * 3) % 9) {
                push(
                    "tool",
                    tools[(s * 5 + turn * 3 + call * 7) % tools.len()].into(),
                    &mut back,
                );
                if (s + turn + call) % 23 == 11 {
                    push("failure", "Tool reported an error".into(), &mut back);
                }
            }
            push(
                "prompt",
                prompts[(s + turn * 2) % prompts.len()].into(),
                &mut back,
            );
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "systemscape-collector-{}-{}",
                std::process::id(),
                ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn file(&self, name: &str, data: &str) -> PathBuf {
            let p = self.0.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, data).unwrap();
            p
        }
        fn collector(&self) -> Collector {
            let mut c = Collector::new(self.0.clone(), self.0.clone(), self.0.join("archive"));
            c.environment_roots.clear();
            c
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn prompt(id: &str) -> String {
        format!("{{\"timestamp\":\"2026-09-12T12:00:00+02:00\",\"type\":\"user\",\"uuid\":\"{id}\",\"sessionId\":\"s\",\"message\":{{\"content\":\"hello\"}}}}\n")
    }
    #[test]
    fn append_partial_replay_and_utc() {
        let f = Fixture::new();
        let a = prompt("a");
        let b = prompt("b");
        let p = f.file(".claude/projects/p/s.jsonl", &format!("{a}{}", &b[..40]));
        let mut c = f.collector();
        c.poll();
        assert_eq!(c.rows().len(), 1);
        assert_eq!(c.rows()[0].at, "2026-09-12T10:00:00.000Z");
        let mut file = fs::OpenOptions::new().append(true).open(p).unwrap();
        file.write_all(&b.as_bytes()[40..]).unwrap();
        file.write_all(a.as_bytes()).unwrap();
        c.poll();
        c.poll();
        assert_eq!(c.rows().len(), 2);
    }
    #[test]
    fn rotation_and_same_inode_rewrite() {
        let f = Fixture::new();
        let p = f.file(".claude/projects/p/s.jsonl", &prompt("a"));
        let mut c = f.collector();
        c.poll();
        fs::write(&p, prompt("b")).unwrap();
        c.poll();
        assert_eq!(c.rows().len(), 2);
        let moved = p.with_extension("old");
        fs::rename(&p, moved).unwrap();
        fs::write(&p, prompt("c")).unwrap();
        c.poll();
        assert_eq!(c.rows().len(), 3);
    }
    #[test]
    fn profile_discovery_metadata_and_bad_types() {
        let f = Fixture::new();
        f.file("profiles/test/.codex/sessions/2026/09/a.jsonl", concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"session-1\",\"cwd\":\"/project\"}}\n",
            "[]\n{broken}\n{\"timestamp\":{},\"payload\":false}\n",
            "{\"timestamp\":\"2026-09-12T10:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"build\"}}\n"));
        let mut c = f.collector();
        c.poll();
        let rows = c.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session, "session-1");
        assert_eq!(rows[0].project, "/project");
        assert_eq!(rows[0].agent, "codex:test");
        assert!(c.coverage().contains("2 read/parse errors"));
    }
    #[test]
    fn archive_replay_and_non_jsonl_exclusion() {
        let f = Fixture::new();
        let row = "{\"timestamp\":1789207200000,\"source_agent_id\":\"a\",\"metadata\":{\"step_id\":\"step\",\"action\":\"test\"},\"outcome\":\"failure\"}\n";
        f.file("archive/events.jsonl", row);
        f.file("archive/events.jsonl.1", row);
        f.file("archive/events.jsonl.gz", "invalid");
        let mut c = f.collector();
        c.poll();
        assert_eq!(c.rows().len(), 1);
        assert_eq!(c.rows()[0].kind, "failure");
        assert_eq!(c.files.len(), 2);
    }
    #[test]
    fn production_numeric_archive_identities_remain_distinct() {
        let f = Fixture::new();
        let data = [7u32, 42, u32::MAX]
            .into_iter()
            .map(|id| {
                serde_json::json!({
                    "timestamp": "2026-09-12T10:00:00Z", "source_agent_id": id,
                    "metadata": {"action":"execute", "outcome":"success"}
                })
                .to_string()
                    + "\n"
            })
            .collect::<String>();
        f.file("archive/events.jsonl", &data);
        let mut c = f.collector();
        c.poll();
        let rows = c.rows();
        assert_eq!(rows.len(), 3);
        let agents: BTreeSet<_> = rows.iter().map(|r| r.agent.as_str()).collect();
        assert_eq!(
            agents,
            BTreeSet::from(["archive:7", "archive:42", "archive:4294967295"])
        );
        assert_eq!(
            rows.iter()
                .map(|r| &r.session)
                .collect::<BTreeSet<_>>()
                .len(),
            3
        );
        let source = c.files[0].clone();
        let mut ctx = Context::default();
        let handoff = normalise(
            &serde_json::json!({"timestamp":0,"source_agent_id":7,"handoff_id":"handoff-a"}),
            &source,
            &mut ctx,
        );
        assert_eq!(handoff[0].session, "handoff-a");
        let unknown = normalise(
            &serde_json::json!({"timestamp":0,"source_agent_id":false}),
            &source,
            &mut ctx,
        );
        assert_eq!(unknown[0].agent, "archive:unknown");
        assert!(unknown[0].session.starts_with("unattributed:"));
    }
    #[test]
    fn cold_scan_discloses_pending_files_and_drains_on_later_polls() {
        let f = Fixture::new();
        let line = serde_json::json!({"ignored": "x".repeat(1100)}).to_string() + "\n";
        let data = line.repeat(1000);
        for i in 0..12 {
            f.file(&format!(".claude/projects/p/{i}.jsonl"), &data);
        }
        let mut c = f.collector();
        c.poll();
        assert!(c.states.len() < 12);
        assert!(!c.coverage().contains("0 files pending"));
        c.poll();
        c.poll();
        assert!(c.coverage().contains("0 files pending"));
    }
    #[test]
    fn bounded_cold_tail_preserves_codex_metadata() {
        let f = Fixture::new();
        let head = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"original-session\",\"cwd\":\"/original\"}}\n";
        let tail = "{\"timestamp\":\"2026-09-12T10:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"recent prompt\"}}\n";
        f.file(
            ".codex/sessions/2026/session.jsonl",
            &format!("{head}{}\n{tail}", "x".repeat(READ_LIMIT + 1024)),
        );
        let mut c = f.collector();
        c.discover();
        let source = c.files[0].clone();
        assert!(c.read_source(&source).unwrap() <= READ_LIMIT);
        assert_eq!(c.rows().len(), 1);
        assert_eq!(c.rows()[0].session, "original-session");
        assert_eq!(c.rows()[0].project, "/original");
        assert!(c.coverage().contains("history limited"));
    }
    #[test]
    fn claude_discovers_subagents_but_excludes_arbitrary_logs() {
        let f = Fixture::new();
        f.file(".claude/projects/p/s/subagents/agent.jsonl", &prompt("a"));
        f.file(".claude/projects/p/debug/other.jsonl", &prompt("b"));
        let mut c = f.collector();
        c.poll();
        assert_eq!(c.rows().len(), 1);
    }
    #[test]
    fn a_subagent_is_its_own_session_linked_to_its_parent_and_tools_keep_whole_paths() {
        let f = Fixture::new();
        let long = format!("/work/{}/main.rs", "deep/".repeat(60));
        let row = serde_json::json!({
            "type": "assistant", "sessionId": "parent-1", "agentId": "kid", "isSidechain": true,
            "uuid": "u1", "timestamp": "2026-01-02T03:04:05Z", "cwd": "/work",
            "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Edit",
                "input": {"file_path": long}}]}
        });
        f.file(
            ".claude/projects/p/parent-1/subagents/agent-kid.jsonl",
            &format!("{row}\n"),
        );
        let mut c = f.collector();
        c.poll();
        let rows = c.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session, "parent-1/kid");
        assert_eq!(rows[0].parent.as_deref(), Some("parent-1"));
        assert_eq!(
            rows[0].path.as_deref(),
            Some(long.as_str()),
            "not cut to 240"
        );
        assert!(rows[0].text.chars().count() <= 240);
    }
    #[test]
    fn the_demo_has_a_subagent_a_contended_file_an_earlier_day_and_a_repeated_failure() {
        let events = demo_events();
        assert!(events
            .iter()
            .any(|e| e.parent.as_deref() == Some("93bc1f6c-demo")));
        let days: BTreeSet<&str> = events.iter().filter_map(|e| e.at.get(..10)).collect();
        assert!(days.len() >= 2);
        let mut editors: HashMap<&str, HashSet<&str>> = HashMap::new();
        for e in events.iter().filter(|e| e.text.starts_with("Edit ")) {
            editors
                .entry(e.path.as_deref().unwrap())
                .or_default()
                .insert(&e.session);
        }
        assert!(editors.values().any(|sessions| sessions.len() > 1));
        let repeats = events
            .iter()
            .filter(|e| e.session == "77e385bc-demo" && e.text == "Bash cargo test --locked")
            .count();
        assert!(repeats >= 3);
    }
    #[test]
    fn controls_and_tool_results_are_not_prompts() {
        assert_eq!(clean("a\u{1b}\u{202e}\u{e0001}b"), "ab");
        let f = Fixture::new();
        f.file(".claude/projects/p/s.jsonl", "{\"timestamp\":\"2026-09-12T10:00:00Z\",\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"result\"},{\"type\":\"tool_result\",\"is_error\":true,\"tool_use_id\":\"x\"}]}}\n");
        let mut c = f.collector();
        c.poll();
        assert_eq!(c.rows().len(), 1);
        assert_eq!(c.rows()[0].kind, "failure");
    }
    #[test]
    fn tool_calls_keep_the_command_or_file_they_were_given() {
        let detail = |v: Value| tool_detail(&v);
        assert_eq!(
            detail(serde_json::json!({"file_path":"/a/b.rs","description":"x"})),
            "/a/b.rs"
        );
        assert_eq!(
            detail(serde_json::json!({"command":"cargo test","description":"Run tests"})),
            "cargo test"
        );
        assert_eq!(
            detail(serde_json::json!({"command":["bash","-lc","ls"]})),
            "bash -lc ls"
        );
        assert_eq!(detail(serde_json::json!({"pattern":"fn main"})), "fn main");
        assert_eq!(
            detail(serde_json::json!({"command":"python3 - <<'E'\nimport os\nE"})),
            "python3 - <<'E'"
        );
        assert_eq!(detail(serde_json::json!({"other":1})), "");

        let call = |v: Value| codex_call(&v);
        assert_eq!(
            call(
                serde_json::json!({"name":"exec","input":"text(await tools.exec_command({cmd:\"pwd; rg \\\"x\\\" -g '*.rs'\"}));"})
            ),
            "exec_command pwd; rg \"x\" -g '*.rs'"
        );
        assert_eq!(
            call(
                serde_json::json!({"name":"exec","input":"text(await tools.mcp__m__memory_search({query:'current focus',limit:3}))"})
            ),
            "mcp__m__memory_search current focus"
        );
        assert_eq!(
            call(
                serde_json::json!({"name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n"})
            ),
            "apply_patch src/lib.rs"
        );
        assert_eq!(
            call(serde_json::json!({"name":"exec","input":"1 + 1"})),
            "exec 1 + 1"
        );
        assert_eq!(
            call(serde_json::json!({
                "name": "exec",
                "input": "tools.exec_command({cmd:\"python - <<'PY'\\nfrom x import y\\nPY\"})"
            })),
            "exec_command python - <<'PY'"
        );
        assert_eq!(first_literal("f(`a\\tb`)"), "a b");
        assert_eq!(
            call(
                serde_json::json!({"name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"ls\"]}"})
            ),
            "shell bash -lc ls"
        );
        assert_eq!(
            call(serde_json::json!({"name":"update_plan","arguments":"not json"})),
            "update_plan "
        );
        assert_eq!(call(serde_json::json!({})), "tool ");
    }

    #[test]
    fn semantic_summaries_model_tokens_and_agy_transcripts_parse_cleanly() {
        assert_eq!(
            compact_action("Bash cd ~/workspace/keybase-port/work && cargo test --locked"),
            "Bash cargo test --locked"
        );
        assert_eq!(compact_action("Bash cd /tmp; ls -la"), "Bash ls -la");
        assert_eq!(
            compact_action("Read /tmp/cd/file.rs"),
            "Read /tmp/cd/file.rs"
        );
        assert_eq!(
            tool_detail(&serde_json::json!({"to": "worker-1", "summary": "review PR #42"})),
            "→ worker-1: review PR #42"
        );
        assert_eq!(short_model("claude-opus-4-5-20251101"), "opus-4-5");
        assert_eq!(format_tokens(42_500), "42k tok");
        assert_eq!(format_tokens(1_500_000), "1.5M tok");

        // Claude model + usage deduplicated across repeated chunks of one message ID.
        let f = Fixture::new();
        let m1 = serde_json::json!({
            "timestamp": "2026-11-24T10:00:00Z", "type": "assistant", "uuid": "u1",
            "sessionId": "s1", "cwd": "/work/proj",
            "message": {
                "id": "msg_1", "model": "claude-opus-5-5",
                "usage": {"input_tokens": 100, "output_tokens": 200, "cache_read_input_tokens": 1000},
                "content": [
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/work/proj/a.rs"}},
                    {"type": "tool_use", "id": "t2", "name": "Edit", "input": {"file_path": "/work/proj/a.rs"}}
                ]
            }
        });
        let m1_dup = serde_json::json!({
            "timestamp": "2026-11-24T10:00:01Z", "type": "assistant", "uuid": "u2",
            "sessionId": "s1", "cwd": "/work/proj",
            "message": {
                "id": "msg_1", "model": "claude-opus-5-5",
                "usage": {"input_tokens": 100, "output_tokens": 200, "cache_read_input_tokens": 1000},
                "content": [
                    {"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": "cargo test"}}
                ]
            }
        });
        f.file(".claude/projects/p/s1.jsonl", &format!("{m1}\n{m1_dup}\n"));
        // Antigravity CLI transcript.
        let agy_u = serde_json::json!({
            "step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-24T10:01:00Z",
            "content": "improve telemetry"
        });
        let agy_p = serde_json::json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-11-24T10:01:05Z",
            "tool_calls": [{"name": "read_file", "arguments": {"Path": "/home/devuser/workspace/systemscape/src/main.rs"}}]
        });
        f.file(
            ".gemini/antigravity-cli/brain/conv-123/.system_generated/logs/transcript.jsonl",
            &format!("{agy_u}\n{agy_p}\n"),
        );
        let mut c = f.collector();
        c.poll();
        let rows = c.rows();
        let claude_rows: Vec<_> = rows.iter().filter(|r| r.agent == "claude").collect();
        assert_eq!(claude_rows.len(), 3);
        assert!(claude_rows
            .iter()
            .all(|r| r.model.as_deref() == Some("opus-5-5")));
        let tok_sum: u64 = claude_rows.iter().filter_map(|r| r.tokens).sum();
        assert_eq!(tok_sum, 1300, "usage for msg_1 is counted once");
        let agy_rows: Vec<_> = rows.iter().filter(|r| r.agent == "agy").collect();
        assert_eq!(agy_rows.len(), 2);
        assert!(agy_rows
            .iter()
            .any(|r| r.session == "conv-123" && r.project == "/workspace/systemscape"));
    }

    #[test]
    fn hot_files_are_polled_every_round_without_starving_behind_cold_files() {
        let f = Fixture::new();
        // Create 80 older files plus 1 fresh live file that receives appends.
        let pad = serde_json::json!({"ignored": "x".repeat(400)}).to_string() + "\n";
        let big = pad.repeat(400); // ~160 KB each
        for i in 0..80 {
            f.file(&format!(".claude/projects/p/old-{i:03}.jsonl"), &big);
        }
        let live = f.file(".claude/projects/p/live.jsonl", &prompt("p1"));
        let mut c = f.collector();
        c.poll();
        assert!(c.rows().iter().any(|r| r.text == "hello"));
        // Append a second prompt to the live file while cold backfill is still mid-way.
        let p2 = "{\"timestamp\":\"2026-09-12T12:05:00Z\",\"type\":\"user\",\"uuid\":\"p2\",\"sessionId\":\"s\",\"message\":{\"content\":\"fresh-update\"}}\n";
        let mut file = fs::OpenOptions::new().append(true).open(&live).unwrap();
        file.write_all(p2.as_bytes()).unwrap();
        c.poll();
        assert!(
            c.rows().iter().any(|r| r.text == "fresh-update"),
            "hot live file must be read on the very next poll"
        );
    }
}

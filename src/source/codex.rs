// OpenAI Codex CLI `Source` implementation.
//
// Codex writes session rollouts to
// `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`. Each line is a
// `RolloutLine { timestamp, type, payload }` envelope; the variants we care
// about are `session_meta`, `turn_context`, `response_item`, and the
// `event_msg` whose inner `payload.type == "token_count"` carries usage.

use super::{ParsedLine, ParsedSession, Source, SourceFile, path_hash};
use crate::usage::{Pricing, Tokens};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub struct Codex;

impl Source for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn logs_dir(&self) -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".codex").join("sessions"))
    }

    fn scan_sources(&self) -> Vec<SourceFile> {
        let mut out: Vec<SourceFile> = Vec::with_capacity(128);
        for root in self.log_roots() {
            scan_yyyy_mm_dd(&root, &mut out);
        }
        out
    }

    fn parse_session(&self, src: &SourceFile) -> Option<ParsedSession> {
        parse_codex_session(src)
    }

    fn parse_messages(&self, path: &Path) -> Option<crate::parse::Session> {
        parse_codex_messages(path)
    }

    fn project_key(&self, _path: &Path, cwd: Option<&str>) -> String {
        // Rollouts live under `~/.codex/sessions/YYYY/MM/DD/`: the path
        // says when a session ran, not what it was about.
        cwd.unwrap_or("unknown").to_owned()
    }

    fn project_name(&self, key: &str, _cwds: &BTreeSet<&str>) -> String {
        super::prettify_cwd(key)
    }

    fn resume_command(&self, session: &crate::parse::Session) -> Option<Vec<String>> {
        Some(vec!["codex".into(), "resume".into(), session.id.clone()])
    }

    fn base_price(&self, model: &str) -> Option<&Pricing> {
        super::prices::get()
            .and_then(|table| table.lookup(&openai_name_candidates(model)))
            .or_else(|| super::prices::builtin_price(model))
            .or_else(|| codex_known(model))
    }

    fn normalize_model<'a>(&self, model: &'a str) -> Cow<'a, str> {
        // OpenAI model IDs ("gpt-5.4", "o3-mini") are already short — no
        // vendor prefix or date suffix to strip.
        Cow::Borrowed(model)
    }
}

// LiteLLM keys OpenAI models both bare and with an `openai/` prefix; try both.
fn openai_name_candidates(name: &str) -> [String; 2] {
    [name.to_string(), format!("openai/{name}")]
}

/// Exact keys for the GPT-5 stack, used when `LiteLLM` hasn't been
/// fetched yet. Not a `contains` guess — `gpt-5.4` does not inherit
/// `gpt-5` any more than `opus-5-5` inherits `opus-5`.
fn codex_known(name: &str) -> Option<&'static Pricing> {
    match name {
        "gpt-5" => Some(&GPT5),
        "gpt-5-mini" => Some(&GPT5_MINI),
        "gpt-5-nano" => Some(&GPT5_NANO),
        _ => None,
    }
}

// OpenAI doesn't bill cache writes separately — the input rate covers
// them — and has no second cache TTL, so both write tiers are the input
// rate here.
const GPT5: Pricing = Pricing {
    input: 1.25,
    output: 10.0,
    cache_write: 1.25,
    cache_write_1h: 1.25,
    cache_read: 0.125,
};
const GPT5_MINI: Pricing = Pricing {
    input: 0.25,
    output: 2.0,
    cache_write: 0.25,
    cache_write_1h: 0.25,
    cache_read: 0.025,
};
const GPT5_NANO: Pricing = Pricing {
    input: 0.05,
    output: 0.40,
    cache_write: 0.05,
    cache_write_1h: 0.05,
    cache_read: 0.005,
};

// ── Scanner ──

// Three-level walk for `<root>/YYYY/MM/DD/*.jsonl`. Avoids generic recursion
// since the layout is fixed and shallow.
fn scan_yyyy_mm_dd(root: &Path, out: &mut Vec<SourceFile>) {
    let Ok(years) = fs::read_dir(root) else {
        return;
    };
    for y in years.flatten() {
        let Ok(months) = fs::read_dir(y.path()) else {
            continue;
        };
        for m in months.flatten() {
            let Ok(days) = fs::read_dir(m.path()) else {
                continue;
            };
            for d in days.flatten() {
                let Ok(files) = fs::read_dir(d.path()) else {
                    continue;
                };
                for f in files.flatten() {
                    let p = f.path();
                    if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    let Ok(meta) = f.metadata() else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs());
                    out.push(SourceFile {
                        path_hash: path_hash(&p),
                        path: p,
                        mtime,
                        size: meta.len(),
                    });
                }
            }
        }
    }
}

// ── Parser ──
//
// Minimal subset of Codex's RolloutItem schema. Each line's `payload`
// is captured as a raw, unparsed span and only deserialized for the
// line types we act on — a `#[serde(flatten)]` or tagged-enum shape
// here would force serde to buffer every line's full payload tree
// (large ignored `response_item` bodies included) into owned
// allocations before the tag dispatch could run. Unknown types skip
// their payload entirely, so a Codex CLI version bump that adds new
// ones doesn't break parsing.

#[derive(Deserialize)]
struct RolloutLine<'a> {
    timestamp: DateTime<Utc>,
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

fn payload_as<T: serde::de::DeserializeOwned>(payload: Option<&RawValue>) -> Option<T> {
    payload.and_then(|r| serde_json::from_str(r.get()).ok())
}

#[derive(Deserialize)]
struct SessionMetaPayload {
    id: String,
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct TurnContextPayload {
    model: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EventMsgPayload {
    TokenCount {
        info: Option<TokenUsageInfo>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct TokenUsageInfo {
    last_token_usage: TokenUsage,
}

#[derive(Deserialize)]
struct TokenUsage {
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    cached_input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
}

/// The API calls behind a rollout's `token_count` events.
///
/// Codex emits the event again, unchanged, on rate-limit-only updates
/// (upstream #14489), so one that repeats the last under the same model is
/// not another call. Rollouts carry no message ids to tell calls apart by:
/// two that differ can report equal counts, so only consecutive repeats
/// are dropped.
#[derive(Default)]
struct Calls {
    model: Option<String>,
    last: Option<Tokens>,
}

impl Calls {
    fn set_model(&mut self, model: String) {
        if self.model.as_ref() != Some(&model) {
            self.last = None;
        }
        self.model = Some(model);
    }

    /// The usage of the call `payload` reports, if it reports a new one.
    fn next(&mut self, payload: Option<&RawValue>) -> Option<Tokens> {
        let EventMsgPayload::TokenCount { info } = payload_as(payload)? else {
            return None;
        };
        let u = info?.last_token_usage;
        let count = |n: i64| u64::try_from(n).unwrap_or(0);
        // Codex counts cached tokens as input too. Cache writes are billed
        // as input, so there is nothing to report for them.
        let cache_read = count(u.cached_input_tokens);
        let tokens = Tokens {
            input: count(u.input_tokens).saturating_sub(cache_read),
            output: count(u.output_tokens),
            cache_read,
            ..Tokens::default()
        };
        (self.last.replace(tokens) != Some(tokens)).then_some(tokens)
    }
}

/// Call `f` with each line of `data` that is a rollout record.
fn for_each_record(data: &[u8], mut f: impl FnMut(&RolloutLine<'_>)) {
    for raw in data.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        if let Ok(line) = serde_json::from_slice(raw) {
            f(&line);
        }
    }
}

fn parse_codex_session(src: &SourceFile) -> Option<ParsedSession> {
    let data = fs::read(&src.path).ok()?;
    let mut s = ParsedSession::default();
    let mut calls = Calls::default();
    for_each_record(&data, |line| {
        let ts = line.timestamp.timestamp();
        match line.kind.as_ref() {
            "session_meta" => {
                if let Some(p) = payload_as::<SessionMetaPayload>(line.payload) {
                    s.cwd = p.cwd;
                    s.started_ts = s.started_ts.or(Some(ts));
                }
            }
            "turn_context" => {
                let context = payload_as::<TurnContextPayload>(line.payload);
                if let Some(model) = context.and_then(|p| p.model) {
                    let _ = s.model.get_or_insert_with(|| model.clone());
                    calls.set_model(model);
                }
            }
            "event_msg" => {
                if let Some(tokens) = calls.next(line.payload) {
                    s.lines.push(ParsedLine {
                        ts,
                        msg_id_hash: None,
                        model: calls.model.clone(),
                        tokens,
                    });
                }
            }
            _ => {}
        }
    });
    // A truncated log can lack its `session_meta`.
    s.started_ts = s.started_ts.or_else(|| s.lines.first().map(|l| l.ts));
    Some(s)
}

// ── Transcript parsing (session browser) ──
//
// `parse_codex_session` above reads only what the token columns need. The TUI and web transcript views want the
// conversation itself, so this second pass maps Codex's `response_item`
// payloads onto the canonical `parse::Message` shape.
//
// Only `response_item` lines become messages. Codex also emits an
// `event_msg`/`user_message` echo of every user turn, and keeping both
// would print each prompt twice — `response_item` is the model-visible
// conversation, so it wins. `event_msg` is read here only for
// `token_count`, which attaches usage to the call it followed.

/// One `response_item` payload, deserialized loosely.
///
/// Every field is optional and an unrecognized `type` falls through to a
/// skip: the Responses API item set grows with each Codex release, and a
/// variant we don't know yet has to degrade to "not rendered" rather
/// than failing the line (and with it the rest of the transcript).
#[derive(Deserialize)]
struct ItemPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    role: Option<String>,
    content: Option<Vec<ContentPart>>,
    /// `reasoning` items carry their visible text here, not in `content`.
    summary: Option<Vec<ContentPart>>,
    name: Option<String>,
    arguments: Option<String>,
    input: Option<String>,
    output: Option<serde_json::Value>,
    action: Option<serde_json::Value>,
}

// Matched on the presence of `text` rather than on the part's `type`:
// `input_text`, `output_text`, `summary_text` and bare `text` all carry
// it, while parts that don't (refusals, images) have nothing to render.
#[derive(Deserialize)]
struct ContentPart {
    text: Option<String>,
}

fn join_text(parts: Option<&[ContentPart]>) -> String {
    let mut out = String::new();
    for p in parts.unwrap_or_default() {
        let Some(t) = p.text.as_deref() else { continue };
        if t.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(t);
    }
    out
}

/// `function_call_output.output` is a bare JSON string in some Codex
/// versions and `{"content": "…", "metadata": {…}}` in others. Render
/// whichever is present, falling back to the raw JSON so a third shape
/// still shows something instead of an empty result block.
fn render_output(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => map
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| v.to_string(), str::to_string),
        other => other.to_string(),
    }
}

/// `local_shell_call.action` is `{"type":"exec","command":["bash","-lc","…"]}`.
/// Join the argv back into the command line the user would recognize.
fn render_action(v: &serde_json::Value) -> String {
    v.get("command")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_else(|| v.to_string())
}

/// Map one `response_item` onto a `Message` and append it.
///
/// Returns without pushing for item types the browser has nothing to
/// show for — that is the graceful-degradation path for future variants.
fn push_item(
    s: &mut crate::parse::Session,
    ts: Option<DateTime<Utc>>,
    model: Option<&str>,
    p: &ItemPayload,
) {
    use crate::parse::{Message, MessageKind};

    let (kind, content, tool_name) = match p.kind.as_deref().unwrap_or("") {
        "message" => {
            let text = join_text(p.content.as_deref());
            match p.role.as_deref().unwrap_or("") {
                "assistant" => (MessageKind::Assistant, text, None),
                // Codex injects environment context, permission blocks
                // and abort notices as `role: "user"` items wrapped in an
                // XML-ish tag. They're scaffolding, not something the
                // user typed, so they render as System and stay out of
                // both the turn count and the session title.
                "user" if !text.starts_with('<') => (MessageKind::User, text, None),
                _ => (MessageKind::System, text, None),
            }
        }
        "reasoning" => {
            let mut text = join_text(p.summary.as_deref());
            if text.is_empty() {
                text = join_text(p.content.as_deref());
            }
            (MessageKind::Thinking, text, None)
        }
        "function_call" | "custom_tool_call" => {
            let body = p
                .arguments
                .clone()
                .or_else(|| p.input.clone())
                .unwrap_or_default();
            (
                MessageKind::ToolUse,
                body,
                Some(p.name.clone().unwrap_or_else(|| "tool".to_owned())),
            )
        }
        "local_shell_call" => (
            MessageKind::ToolUse,
            p.action.as_ref().map(render_action).unwrap_or_default(),
            Some("shell".to_owned()),
        ),
        "function_call_output" | "custom_tool_call_output" => (
            MessageKind::ToolResult,
            p.output.as_ref().map(render_output).unwrap_or_default(),
            None,
        ),
        "web_search_call" => (
            MessageKind::ToolUse,
            String::new(),
            Some("web_search".to_owned()),
        ),
        _ => return,
    };

    // Same keep-rule as the Claude parser: tool calls survive an empty
    // rendered body (an unmodeled tool still happened), everything else
    // with no text is noise.
    if content.is_empty() && kind != MessageKind::ToolUse {
        return;
    }
    if kind == MessageKind::User {
        s.turn_count += 1;
        if s.first_user_msg.is_none() {
            s.first_user_msg = Some(crate::parse::truncated_copy(&content, 200));
        }
    }
    s.messages.push(Message {
        timestamp: ts,
        kind,
        content,
        tokens: None,
        tool_name,
        model: model.map(str::to_owned),
        message_id: None,
    });
}

fn parse_codex_messages(path: &Path) -> Option<crate::parse::Session> {
    use crate::parse::{Message, MessageKind, Session};

    // Fingerprint BEFORE the read: an append racing the parse must leave
    // the per-session cache entry stale, never stamp a fresh
    // (mtime, size) onto content that predates it.
    let fingerprint = crate::parse::file_fingerprint(path)?;
    let data = fs::read(path).ok()?;

    let mut s = Session {
        id: path
            .file_stem()
            .and_then(|x| x.to_str())
            .unwrap_or("unknown")
            .to_owned(),
        file_path: path.to_path_buf(),
        fingerprint: Some(fingerprint),
        ..Session::default()
    };
    let mut calls = Calls::default();
    for_each_record(&data, |line| {
        let ts = Some(line.timestamp);
        match line.kind.as_ref() {
            "session_meta" => {
                if let Some(p) = payload_as::<SessionMetaPayload>(line.payload) {
                    s.id = p.id;
                    s.cwd = p.cwd;
                }
                s.started_at = s.started_at.or(ts);
            }
            "turn_context" => {
                let context = payload_as::<TurnContextPayload>(line.payload);
                if let Some(model) = context.and_then(|p| p.model) {
                    let _ = s.model.get_or_insert_with(|| model.clone());
                    calls.set_model(model);
                }
            }
            "response_item" => {
                if let Some(p) = payload_as::<ItemPayload>(line.payload) {
                    push_item(&mut s, ts, calls.model.as_deref(), &p);
                }
            }
            "event_msg" => {
                let Some(tokens) = calls.next(line.payload) else {
                    return;
                };
                // The count follows the API call it belongs to, so it goes
                // on whatever that call just produced: the assistant
                // message, or the `function_call` when the model went
                // straight to a tool.
                match s.messages.last_mut() {
                    Some(m) if m.tokens.is_none() => m.tokens = Some(tokens.into()),
                    _ => s.messages.push(Message {
                        timestamp: ts,
                        kind: MessageKind::Assistant,
                        content: String::new(),
                        tokens: Some(tokens.into()),
                        tool_name: None,
                        model: calls.model.clone(),
                        message_id: None,
                    }),
                }
            }
            _ => {}
        }
    });

    s.msg_count = u32::try_from(s.messages.len()).unwrap_or(u32::MAX);
    // A truncated or missing `session_meta` would otherwise leave this
    // `None`, sorting the session to the front of every list.
    if s.started_at.is_none() {
        s.started_at = s.messages.first().and_then(|m| m.timestamp);
    }
    Some(s)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    unused_qualifications
)]
mod tests {
    use super::*;

    #[test]
    fn prettify_cwd_strips_users_prefix() {
        assert_eq!(
            super::super::prettify_cwd("/Users/me/code/cclog"),
            "code/cclog"
        );
        assert_eq!(
            super::super::prettify_cwd("/home/me/code/cclog"),
            "code/cclog"
        );
        assert_eq!(
            super::super::prettify_cwd("/opt/work/proj"),
            "/opt/work/proj"
        );
    }

    #[test]
    fn parses_token_count_and_dedups_repeats() {
        // Build a tiny in-memory rollout file mirroring Codex's emitted shape.
        let dir = std::env::temp_dir().join(format!("ccaudit-codex-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("rollout-test.jsonl");
        let body = r#"{"timestamp":"2026-04-21T22:07:55.744Z","type":"session_meta","payload":{"id":"abc-123","cwd":"/Users/me/code/cclog"}}
{"timestamp":"2026-04-21T22:07:55.745Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-04-21T22:07:55.746Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello world"}]}}
{"timestamp":"2026-04-21T22:08:02.245Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":500,"reasoning_output_tokens":100,"total_tokens":1500}}}}
{"timestamp":"2026-04-21T22:08:03.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":500,"reasoning_output_tokens":100,"total_tokens":1500}}}}
"#;
        fs::write(&path, body).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let src = SourceFile {
            path_hash: 1,
            path: path.clone(),
            mtime: 0,
            size: meta.len(),
        };
        let s = parse_codex_session(&src).expect("parse");
        assert_eq!(s.cwd.as_deref(), Some("/Users/me/code/cclog"));
        assert_eq!(s.model.as_deref(), Some("gpt-5.4"));
        // Two identical token_count events → one ParsedLine after dedup.
        assert_eq!(s.lines.len(), 1);
        let line = &s.lines[0];
        assert_eq!(
            line.tokens,
            Tokens {
                input: 800, // 1000 - 200 cached
                output: 500,
                cache_read: 200,
                ..Tokens::default()
            }
        );
        assert_eq!(line.model.as_deref(), Some("gpt-5.4"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    // Writes `body` to a uniquely-named rollout file and hands back the
    // path plus a cleanup guard, so parallel test threads don't collide
    // on a shared filename the way a bare pid would.
    fn rollout(tag: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccaudit-codex-msgs-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join(format!("rollout-{tag}.jsonl"));
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn transcript_maps_every_response_item_kind() {
        let path = rollout(
            "kinds",
            r#"{"timestamp":"2026-04-21T22:07:55.744Z","type":"session_meta","payload":{"id":"abc-123","cwd":"/Users/me/code/cclog"}}
{"timestamp":"2026-04-21T22:07:55.745Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-04-21T22:07:55.746Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"count the files"}]}}
{"timestamp":"2026-04-21T22:07:56.000Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"list then count"}]}}
{"timestamp":"2026-04-21T22:07:57.000Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":\"ls\"}","call_id":"c1"}}
{"timestamp":"2026-04-21T22:07:58.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":{"content":"a.rs\nb.rs"}}}
{"timestamp":"2026-04-21T22:07:59.000Z","type":"response_item","payload":{"type":"local_shell_call","action":{"type":"exec","command":["bash","-lc","wc -l"]}}}
{"timestamp":"2026-04-21T22:08:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"two files"}]}}
{"timestamp":"2026-04-21T22:08:01.000Z","type":"response_item","payload":{"type":"some_future_item","content":[{"type":"output_text","text":"ignored"}]}}
"#,
        );
        let s = parse_codex_messages(&path).expect("parse");

        assert_eq!(s.id, "abc-123");
        assert_eq!(s.cwd.as_deref(), Some("/Users/me/code/cclog"));
        assert_eq!(s.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(s.first_user_msg.as_deref(), Some("count the files"));
        assert_eq!(s.turn_count, 1);

        let got: Vec<(String, &str, Option<&str>)> = s
            .messages
            .iter()
            .map(|m| {
                (
                    m.kind.to_string(),
                    m.content.as_str(),
                    m.tool_name.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("USER".to_owned(), "count the files", None),
                ("THNK".to_owned(), "list then count", None),
                ("TOOL".to_owned(), r#"{"command":"ls"}"#, Some("shell")),
                ("RSLT".to_owned(), "a.rs\nb.rs", None),
                ("TOOL".to_owned(), "bash -lc wc -l", Some("shell")),
                ("ASST".to_owned(), "two files", None),
            ],
            "an unrecognized item type must be skipped, not abort the transcript"
        );
        assert_eq!(s.msg_count, 6);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn transcript_treats_injected_user_items_as_system() {
        // Codex wraps environment context and abort notices as
        // `role: "user"` items. They must not become the session title
        // or inflate the turn count.
        let path = rollout(
            "injected",
            r#"{"timestamp":"2026-04-21T22:07:55.746Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<permissions instructions>"}]}}
{"timestamp":"2026-04-21T22:07:56.746Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}
{"timestamp":"2026-04-21T22:07:57.746Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"real question"}]}}
"#,
        );
        let s = parse_codex_messages(&path).expect("parse");
        let kinds: Vec<String> = s.messages.iter().map(|m| m.kind.to_string()).collect();
        assert_eq!(kinds, vec!["SYS", "SYS", "USER"]);
        assert_eq!(s.turn_count, 1);
        assert_eq!(s.first_user_msg.as_deref(), Some("real question"));
        // `session_meta` was missing — started_at still has to come from
        // somewhere, or the session sorts to the front of every list.
        assert!(s.started_at.is_some());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn transcript_does_not_double_count_user_turns() {
        // `event_msg`/`user_message` echoes the `response_item` the model
        // saw. Rendering both would print every prompt twice.
        let path = rollout(
            "echo",
            r#"{"timestamp":"2026-04-21T22:07:55.746Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}
{"timestamp":"2026-04-21T22:07:55.747Z","type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
        );
        let s = parse_codex_messages(&path).expect("parse");
        assert_eq!(s.messages.len(), 1);
        assert_eq!(s.turn_count, 1);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn transcript_usage_matches_the_cache_pass() {
        // Both passes read the same rollout; a token_count the cache
        // skips as a duplicate must be skipped here too, or the web's
        // hour histogram out-counts `ccaudit daily`.
        let body = r#"{"timestamp":"2026-04-21T22:07:55.744Z","type":"session_meta","payload":{"id":"s1","cwd":"/Users/me/code/x"}}
{"timestamp":"2026-04-21T22:07:55.745Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-04-21T22:07:56.000Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"ls","call_id":"c1"}}
{"timestamp":"2026-04-21T22:07:57.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":50}}}}
{"timestamp":"2026-04-21T22:07:58.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}}
{"timestamp":"2026-04-21T22:07:59.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":50}}}}
{"timestamp":"2026-04-21T22:08:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":2000,"cached_input_tokens":500,"output_tokens":90}}}}
"#;
        let path = rollout("usage", body);
        let meta = fs::metadata(&path).unwrap();
        let cached = parse_codex_session(&SourceFile {
            path_hash: 1,
            path: path.clone(),
            mtime: 0,
            size: meta.len(),
        })
        .expect("cache pass");
        let s = parse_codex_messages(&path).expect("transcript pass");

        let sum = |acc: (u64, u64, u64), t: &crate::parse::TokenUsage| {
            (acc.0 + t.input, acc.1 + t.output, acc.2 + t.cache_read)
        };
        let from_msgs = s
            .messages
            .iter()
            .filter_map(|m| m.tokens.as_ref())
            .fold((0, 0, 0), sum);
        let from_cache = cached.lines.iter().fold((0u64, 0u64, 0u64), |a, l| {
            (
                a.0 + l.tokens.input,
                a.1 + l.tokens.output,
                a.2 + l.tokens.cache_read,
            )
        });
        assert_eq!(from_msgs, from_cache);
        // Two distinct calls survive the dedup; the repeat in between
        // is dropped by both passes.
        assert_eq!(cached.lines.len(), 2);
        assert_eq!(from_msgs, (800 + 1500, 50 + 90, 200 + 500));

        // The first count landed on the tool call it paid for, not on a
        // synthesized assistant row.
        let tooluse = s
            .messages
            .iter()
            .find(|m| m.kind == crate::parse::MessageKind::ToolUse)
            .expect("tool call");
        assert_eq!(tooluse.tokens.map(|t| t.output), Some(50));
        let _ = fs::remove_file(&path);
    }
}

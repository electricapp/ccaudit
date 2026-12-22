// Claude Code `Source` implementation.
//
// Everything provider-specific about Anthropic's Claude Code logs lives
// here: where JSONL files are, how to parse them, how models are priced
// and named. Adding a new provider means adding a sibling of this file;
// no other layer needs to change.

use super::{ParsedLine, ParsedSession, Resume, Source, SourceFile, fnv1a};
use crate::parse::{self, Message, Session};
use crate::usage::Pricing;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct ClaudeCode;

impl Source for ClaudeCode {
    fn id(&self) -> &'static str {
        "claude-code"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn logs_dir(&self) -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".claude").join("projects"))
    }

    fn parse_session(&self, src: &SourceFile) -> Option<ParsedSession> {
        // A fresh per-session cache entry has the messages already, and
        // reading it is about ten times faster than parsing the log.
        if let Some(session) = parse::try_load_cached_full(&src.path) {
            let resume = session
                .fingerprint
                .and_then(|(_, size)| parse::resume_at_end(&src.path, size));
            return Some(to_parsed(&session, resume));
        }
        let (session, resume) = parse::parse_session_resumable(&src.path)?;
        // Kept so that listing sessions right after loading the usage
        // cache, as the TUI and web do, needn't parse the log again.
        parse::save_session_to_cache(&src.path, &session, resume);
        Some(to_parsed(&session, resume))
    }

    // The per-session cache is left for `load_projects` to extend: usage
    // reports never read messages, so writing them here would be work
    // nobody uses.
    fn parse_appended(&self, src: &SourceFile, from: Resume) -> Option<ParsedSession> {
        let (tail, resume) = parse::parse_session_tail(&src.path, from)?;
        Some(to_parsed(&tail, resume))
    }

    fn parse_messages(&self, path: &Path) -> Option<Session> {
        parse::parse_session(path)
    }

    fn parse_messages_resumable(&self, path: &Path) -> Option<(Session, Option<Resume>)> {
        parse::parse_session_resumable(path)
    }

    fn parse_messages_tail(&self, path: &Path, prev: Resume) -> Option<(Session, Option<Resume>)> {
        parse::parse_session_tail(path, prev)
    }

    /// The name of the project's directory under the log root. A session
    /// can move between directories, and its subagents run in worktrees
    /// of their own, but Claude files them all where the work started.
    fn project_key(&self, path: &Path, _cwd: Option<&str>) -> String {
        project_dir(path)
            .and_then(|d| d.file_name()?.to_str())
            .unwrap_or("unknown")
            .to_owned()
    }

    /// The directory the key was encoded from, found among `cwds` and
    /// their parents. Failing that, the shortest of them; and with none
    /// recorded, the key itself, whose dashes may have been anything.
    fn project_name(&self, key: &str, cwds: &BTreeSet<&str>) -> String {
        cwds.iter()
            .flat_map(|c| Path::new(c).ancestors())
            .filter_map(Path::to_str)
            .find(|dir| encodes_to(dir, key))
            .or_else(|| cwds.iter().copied().min_by_key(|c| c.len()))
            .map_or_else(|| name_from_key(key), super::prettify_cwd)
    }

    /// `claude -r` only knows top-level conversations, so a subagent's
    /// transcript reopens the one it ran under.
    fn resume_command(&self, session: &Session) -> Option<Vec<String>> {
        let id = session
            .file_path
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == SUBAGENTS))
            .and_then(Path::parent)
            .unwrap_or(&session.file_path)
            .file_stem()?
            .to_str()?;
        Some(["claude", "-r", id].map(str::to_owned).into())
    }

    fn base_price(&self, model: &str) -> Option<&Pricing> {
        super::prices::get()
            .and_then(|table| table.lookup(&name_candidates(model)))
            .or_else(|| super::prices::builtin_price(model))
    }

    fn normalize_model<'a>(&self, model: &'a str) -> Cow<'a, str> {
        // "claude-opus-4-6-20251205" → "opus-4-6"
        let name = model.strip_prefix("claude-").unwrap_or(model);
        Cow::Borrowed(super::prices::strip_date_suffix(name))
    }

    // Compaction and other local events, logged as if a model had
    // answered. Nothing was billed for them.
    fn skip_model(&self, model: &str) -> bool {
        model == "<synthetic>"
    }
}

/// The names LiteLLM may list a Claude model under: as logged, then
/// without its date.
fn name_candidates(model: &str) -> Vec<String> {
    let mut names = vec![model.to_owned(), format!("anthropic/{model}")];
    let undated = super::prices::strip_date_suffix(model);
    if undated != model {
        names.push(undated.to_owned());
        names.push(format!("anthropic/{undated}"));
    }
    names
}

/// Directory of a session's subagent transcripts, at
/// `<project>/<session id>/subagents/`.
const SUBAGENTS: &str = "subagents";

/// The project directory a log belongs to: the one directly below its log
/// root, or the root itself when that was pointed at a single project.
fn project_dir(path: &Path) -> Option<&Path> {
    static ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let roots = ROOTS.get_or_init(|| ClaudeCode.log_roots());
    let depth_below = |root: &PathBuf| {
        let below: Vec<_> = path.strip_prefix(root).ok()?.components().collect();
        let root_is_project = below.len() < 2 || below.get(1)?.as_os_str() == SUBAGENTS;
        Some(below.len() - usize::from(!root_is_project))
    };
    match roots.iter().find_map(depth_below) {
        Some(depth) => path.ancestors().nth(depth),
        None => path.parent(),
    }
}

/// Whether Claude Code files sessions run in `dir` under the name `key`:
/// everything but ASCII letters and digits becomes a dash.
fn encodes_to(dir: &str, key: &str) -> bool {
    dir.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .eq(key.chars())
}

fn name_from_key(key: &str) -> String {
    let parts: Vec<&str> = key.split('-').filter(|s| !s.is_empty()).collect();
    super::prettify_user_path(&parts).unwrap_or_else(|| key.to_owned())
}

/// The usage in `session`. Each content block of a message repeats the
/// message's usage; the cache builder folds those by id.
fn to_parsed(session: &Session, resume: Option<Resume>) -> ParsedSession {
    ParsedSession {
        started_ts: session.started_at.map(|t| t.timestamp()),
        model: session.model.clone(),
        cwd: session.cwd.clone(),
        lines: session.messages.iter().filter_map(usage_line).collect(),
        resume,
    }
}

fn usage_line(msg: &Message) -> Option<ParsedLine> {
    Some(ParsedLine {
        ts: msg.timestamp?.timestamp(),
        msg_id_hash: msg.message_id.as_deref().map(|id| fnv1a(id.as_bytes())),
        model: msg.model.clone(),
        tokens: msg.tokens?.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "-Users-me-code-foo-bar";

    fn name(cwds: &[&str]) -> String {
        ClaudeCode.project_name(KEY, &cwds.iter().copied().collect())
    }

    #[test]
    fn a_project_is_named_after_the_directory_it_encodes() {
        assert_eq!(name(&["/Users/me/code/foo-bar"]), "code/foo-bar");
        assert_eq!(name(&["/Users/me/code/foo/bar"]), "code/foo/bar");
        // Subagents and later `cd`s don't rename it, whichever is newest.
        assert_eq!(
            name(&[
                "/Users/me/code/foo-bar/.claude/worktrees/agent-1",
                "/Users/me/code/foo-bar/crates/core",
                "/private/tmp/x",
            ]),
            "code/foo-bar"
        );
    }

    #[test]
    fn a_project_no_directory_encodes_to_still_gets_a_name() {
        assert_eq!(name(&["/srv/moved/here", "/srv/moved"]), "/srv/moved");
        assert_eq!(name(&[]), "code/foo/bar");
    }

    #[test]
    fn a_subagent_resumes_its_parent_conversation() {
        let command = |path: &str| {
            ClaudeCode.resume_command(&Session {
                file_path: path.into(),
                ..Session::default()
            })
        };
        let parent = Some(vec!["claude".into(), "-r".into(), "abc".into()]);
        assert_eq!(command("/logs/p/abc.jsonl"), parent);
        assert_eq!(command("/logs/p/abc/subagents/agent-1.jsonl"), parent);
        assert_eq!(
            command("/logs/p/abc/subagents/workflows/wf_1/a.jsonl"),
            parent
        );
    }
}

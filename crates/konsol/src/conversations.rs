//! Earlier conversations from the agents' own history files, read-only.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

/// Newest files looked at per agent.
const MAX_FILES: usize = 200;
/// Only the start is read; a history file can be hundreds of megabytes.
const HEAD: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Conversation {
    pub agent: String,
    pub session: String,
    pub cwd: String,
    pub title: String,
    pub at: SystemTime,
}

/// An agent and the folder in which it keeps its history.
#[derive(Debug, Clone)]
pub(crate) struct Source {
    pub agent: String,
    pub codex: bool,
    pub home: PathBuf,
}

fn files(dir: &Path, depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            files(&path, depth - 1, out);
        } else if kind.is_file()
            && depth == 0
            && path.extension().is_some_and(|e| e == "jsonl")
            && let Ok(at) = entry.metadata().and_then(|m| m.modified())
        {
            out.push((at, path));
        }
    }
}

fn records(path: &Path) -> impl Iterator<Item = Value> {
    let file = std::fs::File::open(path).ok();
    file.into_iter()
        .flat_map(|f| {
            BufReader::new(f.take(HEAD))
                .split(b'\n')
                .map_while(Result::ok)
        })
        .filter_map(|line| serde_json::from_slice(&line).ok())
}

fn message_text(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .find(|t| !t.trim_start().starts_with('<'))?
            .to_string(),
        _ => return None,
    };
    let text = crate::desktop_notify::plain(&text, 100);
    // Commands and context that the program itself adds.
    let own = text.is_empty() || text.starts_with('<') || text.starts_with("Caveat:");
    (!own).then_some(text)
}

fn claude(path: &Path) -> Option<(String, String, String)> {
    let session = path.file_stem()?.to_str()?.to_string();
    let mut cwd = None;
    for r in records(path) {
        // Helper agents and scripted runs are not conversations.
        if r["isSidechain"] == true || r["entrypoint"].as_str().is_some_and(|e| e != "cli") {
            return None;
        }
        if cwd.is_none() {
            cwd = r["cwd"].as_str().map(str::to_string);
        }
        if r["type"] == "user"
            && r["isMeta"] != true
            && let Some(title) = message_text(&r["message"]["content"])
        {
            return Some((session, cwd?, title));
        }
    }
    None
}

fn codex(path: &Path) -> Option<(String, String, String)> {
    let mut meta = None;
    for r in records(path) {
        let p = &r["payload"];
        if r["type"] == "session_meta" {
            if p["source"].as_str().is_some_and(|s| s == "exec") || p["source"].is_object() {
                return None;
            }
            meta = Some((
                p["id"].as_str()?.to_string(),
                p["cwd"].as_str()?.to_string(),
            ));
        } else if p["type"] == "message"
            && p["role"] == "user"
            && let Some(title) = message_text(&p["content"])
        {
            let (session, cwd) = meta?;
            return Some((session, cwd, title));
        }
    }
    None
}

/// Newest first. Conversations whose folder is gone are left out.
pub(crate) fn collect(sources: &[Source]) -> Vec<Conversation> {
    let mut all = Vec::new();
    for source in sources {
        let mut found = Vec::new();
        if source.codex {
            files(&source.home.join("sessions"), 3, &mut found);
        } else {
            files(&source.home.join("projects"), 1, &mut found);
        }
        found.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        for (at, path) in found.into_iter().take(MAX_FILES) {
            let read = if source.codex { codex } else { claude };
            if let Some((session, cwd, title)) = read(&path)
                && crate::agent_link::valid_session_id(&session)
                && Path::new(&cwd).is_dir()
            {
                all.push(Conversation {
                    agent: source.agent.clone(),
                    session,
                    cwd,
                    title,
                    at,
                });
            }
        }
    }
    all.sort_by_key(|c| std::cmp::Reverse(c.at));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_conversations_and_leaves_out_helpers() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().to_str().unwrap();
        let write = |rel: &str, lines: &[Value]| {
            let path = tmp.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text: Vec<String> = lines.iter().map(Value::to_string).collect();
            std::fs::write(path, text.join("\n")).unwrap();
        };
        let user = |cwd: &str, entry: &str, side: bool, text: &str| {
            serde_json::json!({"type": "user", "cwd": cwd, "entrypoint": entry,
                "isSidechain": side, "message": {"content": text}})
        };
        write(
            "c/projects/p/11111111-aaaa.jsonl",
            &[
                serde_json::json!({"type": "mode"}),
                user(cwd, "cli", false, "<command-name>/clear</command-name>"),
                user(cwd, "cli", false, "Fix the\nlogin"),
            ],
        );
        write(
            "c/projects/p/22222222-aaaa.jsonl",
            &[user(cwd, "sdk-cli", false, "script")],
        );
        write(
            "c/projects/p/33333333-aaaa.jsonl",
            &[user(cwd, "cli", true, "helper")],
        );
        write(
            "c/projects/p/44444444-aaaa.jsonl",
            &[user("/gone", "cli", false, "gone")],
        );
        write(
            "x/sessions/2026/12/22/rollout.jsonl",
            &[
                serde_json::json!({"type": "session_meta", "payload": {"id": "55555555-bbbb", "cwd": cwd, "source": "cli"}}),
                serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                    "content": [{"text": "<environment_context>"}, {"text": "Add tests"}]}}),
            ],
        );
        let source = |agent: &str, codex, dir| Source {
            agent: agent.into(),
            codex,
            home: tmp.path().join(dir),
        };
        let found = collect(&[source("claude", false, "c"), source("codex", true, "x")]);
        let mut titles: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|c| (c.agent.as_str(), c.session.as_str(), c.title.as_str()))
            .collect();
        titles.sort();
        assert_eq!(
            titles,
            [
                ("claude", "11111111-aaaa", "Fix the login"),
                ("codex", "55555555-bbbb", "Add tests"),
            ]
        );
    }
}

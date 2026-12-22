//! Per-tab wiring between Konsol and the coding-agent CLIs it starts in a
//! terminal: status hooks, session resume, automatic approvals and MCP limits.
//!
//! Everything is passed for one session only (flags, environment or files in
//! Konsol's own state directory); the user's agent configuration is not edited.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::config::state_dir;

/// Slightly above the longest wait Konsol's own tools allow (one hour), so the
/// agent's MCP client never gives up before Konsol answers.
pub(crate) const MCP_CALL_TIMEOUT_SECS: u64 = 3_700;

/// OpenCode v2 plugin: reports turns, permissions and questions.
const OPENCODE_PLUGIN: &str = r#"// Written by Konsol for one tab; safe to delete.
const EVENTS = [
  "session.created",
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "permission.asked",
  "permission.replied",
  "form.created",
  "form.replied",
  "form.cancelled",
];

export default {
  id: "konsol.status",
  setup(ctx) {
    const url = ctx.options?.url;
    if (!url) return;
    const children = new Set();
    const abort = new AbortController();
    const send = (body) =>
      fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
        signal: AbortSignal.timeout(3000),
      }).catch(() => {});
    void (async () => {
      for await (const { type, data } of ctx.event.subscribe({ types: EVENTS, signal: abort.signal })) {
        const session = data?.sessionID ?? data?.form?.sessionID;
        if (type === "session.created") {
          if (data?.parentID) children.add(session);
          continue;
        }
        const child = children.has(session);
        // A subagent's turns are not the tab's turns, but its questions are.
        if (child && type.startsWith("session.")) continue;
        const message =
          type === "permission.asked"
            ? `Permission: ${[data.action, ...(data.resources ?? [])].join(" ")}`
            : type === "form.created"
              ? (data.form?.fields?.[0]?.description ?? data.form?.title)
              : undefined;
        await send({ event: type, session_id: child ? undefined : session, message });
      }
    })().catch(() => {});
    return () => abort.abort();
  },
};
"#;

/// Codex calls `notify` with the event JSON as last argument. Arguments after
/// the URL are the user's own `notify` program, which still runs.
const CODEX_NOTIFY: &str = r#"#!/bin/sh
# Written by Konsol for one tab; safe to delete.
url=$1
shift
for last in "$@"; do :; done
printf '%s' "$last" | curl -s -m 5 -X POST -H 'content-type: application/json' --data-binary @- "$url" >/dev/null 2>&1
[ "$#" -gt 1 ] && exec "$@"
exit 0
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentKind {
    Claude,
    Codex,
    OpenCode,
    Antigravity,
}

impl AgentKind {
    pub fn from_name(agent: Option<&str>) -> Option<Self> {
        match agent? {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            "antigravity" | "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }
}

/// Session ids end up on a command line, so only plain tokens are accepted.
pub(crate) fn valid_session_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn has_flag(args: &[String], flags: &[&str]) -> bool {
    args.iter().any(|a| {
        flags
            .iter()
            .any(|f| a == f || a.strip_prefix(f).is_some_and(|rest| rest.starts_with('=')))
    })
}

/// Continue session `id` instead of starting an empty one.
/// Returns false when the arguments already choose a session.
pub(crate) fn add_resume_args(kind: AgentKind, id: &str, args: &mut Vec<String>) -> bool {
    let own = [
        "--resume",
        "-r",
        "--continue",
        "-c",
        "--session",
        "-s",
        "--session-id",
        "--conversation",
        "resume",
    ];
    // For Codex `-c` and `-s` mean config and sandbox.
    let taken = match kind {
        AgentKind::Codex => args.iter().any(|a| !a.starts_with('-') && a == "resume"),
        _ => has_flag(args, &own),
    };
    if taken || !valid_session_id(id) {
        return false;
    }
    match kind {
        AgentKind::Claude => args.extend(["--resume".into(), id.into()]),
        AgentKind::OpenCode => args.extend(["--session".into(), id.into()]),
        AgentKind::Antigravity => args.extend(["--conversation".into(), id.into()]),
        AgentKind::Codex => {
            args.insert(0, "resume".into());
            args.push(id.into());
        }
    }
    true
}

/// Flags that let the agent work without asking for every step. These are the
/// CLIs' reviewed automatic modes, never the ones that switch checks off.
/// `help` is the CLI's `--help` text: older versions reject unknown flags.
pub(crate) fn auto_mode_args(
    kind: AgentKind,
    args: &[String],
    help: &str,
) -> &'static [&'static str] {
    match kind {
        AgentKind::Claude
            if help.contains("--permission-mode")
                && help.contains("\"auto\"")
                && !has_flag(
                    args,
                    &["--permission-mode", "--dangerously-skip-permissions"],
                ) =>
        {
            &["--permission-mode", "auto"]
        }
        AgentKind::Codex
            if help.contains("--approve-for-me")
                && !has_flag(
                    args,
                    &[
                        "-a",
                        "--ask-for-approval",
                        "-s",
                        "--sandbox",
                        "--approve-for-me",
                        "--full-auto",
                        "--yolo",
                        "--dangerously-bypass-approvals-and-sandbox",
                    ],
                ) =>
        {
            &["--approve-for-me"]
        }
        AgentKind::OpenCode if help.contains("--auto ") && !has_flag(args, &["--auto"]) => {
            &["--auto"]
        }
        AgentKind::Antigravity
            if help.contains("accept-edits, auto")
                && !has_flag(args, &["--mode", "--dangerously-skip-permissions"]) =>
        {
            &["--mode", "auto"]
        }
        _ => &[],
    }
}

/// `--help` output of a CLI, read once per program.
pub(crate) fn cli_help(program: &str) -> String {
    if cfg!(test) {
        return String::new();
    }
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(text) = cache.lock().ok().and_then(|map| map.get(program).cloned()) {
        return text;
    }
    let text = std::process::Command::new(program)
        .arg("--help")
        .stdin(std::process::Stdio::null())
        .output()
        .map(|out| {
            format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .unwrap_or_default();
    if let Ok(mut map) = cache.lock() {
        map.insert(program.to_string(), text.clone());
    }
    text
}

fn links_root() -> PathBuf {
    let state = if cfg!(test) {
        std::env::temp_dir().join("konsol-tests")
    } else {
        state_dir()
    };
    state.join("agent-links")
}

/// Private directory for one tab. The process id keeps two running Konsol
/// instances (which both have a `tab-1`) apart.
pub(crate) fn link_dir(tab_id: &str) -> PathBuf {
    // Tests run at the same time in one process and all have a `tab-1`.
    #[cfg(test)]
    let tab_id = &format!("{tab_id}-{:?}", std::thread::current().id());
    links_root().join(link_name(tab_id))
}

/// Unique name for what belongs to a tab.
pub(crate) fn link_name(tab_id: &str) -> String {
    format!("{}-{tab_id}", std::process::id())
}

/// `kept` is the name of a terminal that an earlier Konsol may have started.
pub(crate) fn remove_link_dir(tab_id: &str, kept: Option<&str>) {
    let dir = match kept {
        Some(name) => links_root().join(name),
        None => link_dir(tab_id),
    };
    let _ = std::fs::remove_dir_all(dir);
}

/// Remove directories left behind by Konsol processes that no longer run.
/// Terminals in `kept` still run and use theirs.
pub(crate) fn sweep_stale_links(kept: &[String]) {
    if !Path::new("/proc/self").exists() {
        return;
    }
    for entry in std::fs::read_dir(links_root())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|n| n.split_once('-')).map(|p| p.0);
        if let Some(pid) = pid.and_then(|p| p.parse::<u32>().ok())
            && !Path::new(&format!("/proc/{pid}")).exists()
            && !kept.iter().any(|k| name.to_str() == Some(k))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The files hold the task token, so only the user may read them.
pub(crate) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut dir = std::fs::DirBuilder::new();
    dir.recursive(true);
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        dir.mode(0o700);
        file.mode(0o600);
    }
    if let Some(parent) = path.parent() {
        dir.create(parent)?;
    }
    file.open(path)?.write_all(text.as_bytes())
}

/// Claude Code: MCP file for `--mcp-config`. Returns its path.
pub(crate) fn write_claude_mcp(dir: &Path, url: &str) -> std::io::Result<PathBuf> {
    let path = dir.join("mcp.json");
    let config = json!({ "mcpServers": { "konsol": {
        "type": "http",
        "url": url,
        // Without it Claude Code gives up after a minute.
        "timeout": MCP_CALL_TIMEOUT_SECS * 1000,
    }}});
    write_private(&path, &config.to_string())?;
    Ok(path)
}

/// Claude Code: settings file for `--settings` with HTTP status hooks.
pub(crate) fn claude_settings(hook_url: &str, allow_konsol_tools: bool) -> Value {
    let hooks: serde_json::Map<String, Value> = [
        "UserPromptSubmit",
        "PostToolUse",
        "PermissionRequest",
        "Notification",
        "Stop",
        "StopFailure",
        "Interrupt",
        "SessionEnd",
    ]
    .into_iter()
    .map(|event| {
        (
            event.to_string(),
            json!([{ "hooks": [{ "type": "http", "url": hook_url, "timeout": 5 }] }]),
        )
    })
    .collect();
    let mut settings = json!({ "hooks": hooks });
    if allow_konsol_tools {
        settings["permissions"] = json!({ "allow": ["mcp__konsol"] });
    }
    settings
}

pub(crate) fn add_claude_settings(
    dir: &Path,
    hook_url: &str,
    auto: bool,
    args: &mut Vec<String>,
) -> std::io::Result<()> {
    if has_flag(args, &["--settings"]) {
        return Ok(());
    }
    let path = dir.join("claude-settings.json");
    write_private(&path, &claude_settings(hook_url, auto).to_string())?;
    args.extend(["--settings".into(), path.to_string_lossy().into_owned()]);
    Ok(())
}

/// Codex: a `notify` program that reports the end of every turn.
pub(crate) fn add_codex_notify(
    dir: &Path,
    hook_url: &str,
    args: &mut Vec<String>,
) -> std::io::Result<()> {
    if args.iter().any(|a| a.starts_with("notify=")) {
        return Ok(());
    }
    let path = dir.join("codex-notify.sh");
    write_private(&path, CODEX_NOTIFY)?;
    let mut notify = vec![
        "sh".to_string(),
        path.to_string_lossy().into_owned(),
        hook_url.to_string(),
    ];
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")));
    if let Some(text) = codex_home.and_then(|h| std::fs::read_to_string(h.join("config.toml")).ok())
    {
        notify.extend(codex_user_notify(&text));
    }
    args.extend(["-c".into(), format!("notify={}", json!(notify))]);
    Ok(())
}

fn codex_user_notify(config: &str) -> Vec<String> {
    toml::from_str::<toml::Value>(config)
        .ok()
        .and_then(|v| v.get("notify")?.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// OpenCode v2: plugin entry for `OPENCODE_CONFIG_CONTENT`.
pub(crate) fn opencode_plugin(dir: &Path, hook_url: &str) -> std::io::Result<Value> {
    let plugin = dir.join("opencode");
    write_private(&plugin.join("server.js"), OPENCODE_PLUGIN)?;
    Ok(json!({
        "package": plugin.to_string_lossy(),
        "options": { "url": hook_url },
    }))
}

/// Antigravity: an extra workspace directory whose `.agents` folder registers
/// this tab's MCP endpoint and hooks, so tabs do not share one identity.
pub(crate) fn add_antigravity_dir(
    dir: &Path,
    mcp_url: &str,
    hook_url: &str,
    args: &mut Vec<String>,
) -> std::io::Result<()> {
    let root = dir.join("konsol-link");
    let agents = root.join(".agents");
    write_private(
        &agents.join("mcp_config.json"),
        &json!({ "mcpServers": { "konsol": { "url": mcp_url } } }).to_string(),
    )?;
    let command = |event: &str| {
        // The hook's output must be a JSON object; `{}` changes nothing.
        json!([{
            "type": "command",
            "timeout": 5,
            "command": format!(
                "curl -s -m 3 -X POST -H 'content-type: application/json' --data-binary @- '{hook_url}&event={event}' >/dev/null 2>&1; echo '{{}}'"
            ),
        }])
    };
    write_private(
        &agents.join("hooks.json"),
        &json!({ "konsol-status": {
            "PreInvocation": command("PreInvocation"),
            "Stop": command("Stop"),
        }})
        .to_string(),
    )?;
    args.extend(["--add-dir".into(), root.to_string_lossy().into_owned()]);
    if !has_flag(args, &["--server", "--no-server"]) {
        args.push("--no-server".into());
    }
    Ok(())
}

/// What a provider hook says about the agent's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookKind {
    /// A new turn began.
    TurnStarted,
    /// The current turn goes on.
    Working,
    TurnEnded,
    NeedsInput,
    /// Worth logging only.
    Info,
    Ignored,
}

pub(crate) fn classify_hook(event: &str, payload: Option<&Value>) -> HookKind {
    let name: String = event
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let field = |key: &str| payload.and_then(|p| p.get(key));
    match name.as_str() {
        // The agent may just have reported its status through this very tool.
        "posttooluse"
            if field("tool_name")
                .and_then(Value::as_str)
                .is_some_and(|tool| tool.starts_with("mcp__konsol")) =>
        {
            HookKind::Ignored
        }
        "userpromptsubmit" | "preinvocation" | "sessionexecutionstarted" => HookKind::TurnStarted,
        "pretooluse" | "posttooluse" | "sessionstart" | "working" | "permissionreplied"
        | "formreplied" | "formcancelled" => HookKind::Working,
        "stop" => {
            // Background work will wake the agent again by itself.
            let background = field("background_tasks")
                .and_then(Value::as_array)
                .is_some_and(|tasks| !tasks.is_empty())
                || field("fullyIdle").and_then(Value::as_bool) == Some(false);
            if background {
                HookKind::Working
            } else {
                HookKind::TurnEnded
            }
        }
        "turncomplete"
        | "agentturncomplete"
        | "idle"
        | "stopfailure"
        | "interrupt"
        | "sessionexecutionsucceeded"
        | "sessionexecutionfailed"
        | "sessionexecutioninterrupted" => HookKind::TurnEnded,
        "permissionrequest" | "permissionasked" | "formcreated" => HookKind::NeedsInput,
        "notification" => match field("notification_type").and_then(Value::as_str) {
            None | Some("permission_prompt" | "elicitation_dialog" | "agent_needs_input") => {
                HookKind::NeedsInput
            }
            Some(_) => HookKind::Info,
        },
        _ => HookKind::Info,
    }
}

/// Session id under the names the different agents use.
pub(crate) fn hook_session_id(payload: Option<&Value>) -> Option<&str> {
    ["session_id", "conversationId", "thread-id"]
        .into_iter()
        .find_map(|key| payload?.get(key)?.as_str())
        .filter(|id| valid_session_id(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn resume_uses_each_agents_own_syntax() {
        let id = "01a29d8e-959b-7c72";
        for (kind, want) in [
            (AgentKind::Claude, vec!["-x", "--resume", id]),
            (AgentKind::OpenCode, vec!["-x", "--session", id]),
            (AgentKind::Antigravity, vec!["-x", "--conversation", id]),
            (AgentKind::Codex, vec!["resume", "-x", id]),
        ] {
            let mut args = strings(&["-x"]);
            assert!(add_resume_args(kind, id, &mut args));
            assert_eq!(args, want);
        }
        let mut codex = strings(&["-c", "a=1", "-s", "read-only"]);
        assert!(add_resume_args(AgentKind::Codex, id, &mut codex));
        let mut own = strings(&["--continue"]);
        assert!(!add_resume_args(AgentKind::Claude, id, &mut own));
        for bad in ["", "--resume", "a b c d e f g", "$(reboot)xx", "-abcdefgh"] {
            assert!(!valid_session_id(bad), "{bad}");
        }
    }

    #[test]
    fn auto_mode_needs_support_and_respects_user_flags() {
        let claude = "--permission-mode <mode> (choices: \"acceptEdits\", \"auto\")";
        assert_eq!(
            auto_mode_args(AgentKind::Claude, &[], claude),
            ["--permission-mode", "auto"]
        );
        assert!(auto_mode_args(AgentKind::Claude, &[], "old help").is_empty());
        let own = strings(&["--permission-mode=plan"]);
        assert!(auto_mode_args(AgentKind::Claude, &own, claude).is_empty());
        let sandboxed = strings(&["-s", "read-only"]);
        assert!(auto_mode_args(AgentKind::Codex, &sandboxed, "--approve-for-me").is_empty());
        for kind in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::OpenCode,
            AgentKind::Antigravity,
        ] {
            let help = format!("{claude} --approve-for-me --auto  (accept-edits, auto, plan)");
            let args = auto_mode_args(kind, &[], &help);
            assert!(!args.is_empty());
            assert!(!args.iter().any(|a| a.contains("dangerous")));
        }
    }

    #[test]
    fn hooks_of_all_agents_are_understood() {
        use HookKind::*;
        let cases = [
            ("UserPromptSubmit", json!({}), TurnStarted),
            ("PreInvocation", json!({}), TurnStarted),
            ("session.execution.started", json!({}), TurnStarted),
            ("Stop", json!({"background_tasks": []}), TurnEnded),
            ("Stop", json!({"background_tasks": [{}]}), Working),
            ("Stop", json!({"fullyIdle": false}), Working),
            ("Stop", json!({"fullyIdle": true}), TurnEnded),
            ("agent-turn-complete", json!({}), TurnEnded),
            ("session.execution.interrupted", json!({}), TurnEnded),
            ("permission.asked", json!({}), NeedsInput),
            ("form.created", json!({}), NeedsInput),
            ("permission.replied", json!({}), Working),
            ("Notification", json!({}), NeedsInput),
            (
                "Notification",
                json!({"notification_type": "permission_prompt"}),
                NeedsInput,
            ),
            (
                "Notification",
                json!({"notification_type": "auth_success"}),
                Info,
            ),
            ("PostToolUse", json!({"tool_name": "Bash"}), Working),
            (
                "PostToolUse",
                json!({"tool_name": "mcp__konsol__task_complete"}),
                Ignored,
            ),
            ("SessionEnd", json!({}), Info),
        ];
        for (event, payload, want) in cases {
            assert_eq!(
                classify_hook(event, Some(&payload)),
                want,
                "{event} {payload}"
            );
        }
        for key in ["session_id", "conversationId", "thread-id"] {
            let payload = json!({ key: "ses_d62723bbaffe" });
            assert_eq!(hook_session_id(Some(&payload)), Some("ses_d62723bbaffe"));
        }
        assert_eq!(hook_session_id(Some(&json!({"session_id": "a; b"}))), None);
    }

    #[test]
    fn link_files_are_private_and_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("1-tab-1");
        let url = "http://127.0.0.1:1/hooks/event?task=t&token=k&reply=none";
        let mut args = Vec::new();
        add_claude_settings(&dir, url, true, &mut args).unwrap();
        add_antigravity_dir(&dir, "http://127.0.0.1:1/mcp", url, &mut args).unwrap();
        opencode_plugin(&dir, url).unwrap();
        let settings: Value =
            serde_json::from_str(&std::fs::read_to_string(&args[1]).unwrap()).unwrap();
        assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["url"], url);
        assert_eq!(settings["permissions"]["allow"][0], "mcp__konsol");
        assert!(claude_settings(url, false).get("permissions").is_none());
        assert_eq!(args[2], "--add-dir");
        assert_eq!(args[4], "--no-server");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(Path::new(&args[1])), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }
    }

    #[test]
    fn codex_notify_keeps_the_users_own_program() {
        assert_eq!(
            codex_user_notify("notify = [\"notify-send\", \"Codex\"]"),
            ["notify-send", "Codex"]
        );
        assert!(codex_user_notify("model = \"x\"").is_empty());

        // The user's program receives its own arguments plus the event.
        let tmp = tempfile::tempdir().unwrap();
        let mut args = Vec::new();
        add_codex_notify(tmp.path(), "http://127.0.0.1:9/x", &mut args).unwrap();
        let out = std::process::Command::new("sh")
            .arg(tmp.path().join("codex-notify.sh"))
            .args(["http://127.0.0.1:9/x", "echo", "mine", "{\"type\":\"a b\"}"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "mine {\"type\":\"a b\"}\n"
        );
    }
}

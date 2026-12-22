#![cfg_attr(test, allow(dead_code))]
//! Best-effort agent subscription usage/limits collection for the Usage dialog.
//!
//! Providers:
//! - Claude: reads Claude Code OAuth credentials (env, config file, or macOS
//!   Keychain) and queries Anthropic's OAuth usage endpoint.
//! - Codex: queries the installed, signed-in Codex CLI through its local
//!   app-server JSON-RPC (`account/rateLimits/read`).
//! - OpenCode: reads local session usage from the OpenCode database; when an
//!   OpenCode Go credential exists also estimates the 5-hour / weekly / monthly
//!   cost windows from local messages.
//! - Other installed agents: listed with a clear "no quota endpoint" note.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::{Datelike, TimeZone, Utc};
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
pub struct UsageWindow {
    pub label: String,
    pub used_percent: f32,
    pub reset_at: Option<i64>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentUsage {
    pub id: String,
    pub name: String,
    pub plan: Option<String>,
    pub source: String,
    pub windows: Vec<UsageWindow>,
    pub notes: Vec<String>,
    pub error: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct UsageSnapshot {
    pub agents: Vec<AgentUsage>,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct UsageTarget {
    pub id: String,
    pub name: String,
    pub command: String,
    /// Built-in agent that a profile is based on.
    pub family: String,
    pub env: Env,
}

type Env = std::collections::BTreeMap<String, String>;

pub fn display_name(agent_id: &str) -> String {
    match agent_id.trim().to_ascii_lowercase().as_str() {
        "claude" => "Claude".to_string(),
        "codex" => "Codex".to_string(),
        "opencode" => "OpenCode".to_string(),
        "antigravity" => "Antigravity".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

pub fn collect(targets: &[UsageTarget]) -> UsageSnapshot {
    let updated_at = chrono::Local::now().format("%H:%M:%S").to_string();
    let mut agents = Vec::new();
    for target in targets {
        let mut agent = AgentUsage {
            id: target.id.clone(),
            name: target.name.clone(),
            source: "local".to_string(),
            updated_at: updated_at.clone(),
            ..Default::default()
        };
        match target.family.to_ascii_lowercase().as_str() {
            "claude" => collect_claude(&mut agent, &target.env),
            "codex" => collect_codex(&mut agent, &target.command, &target.env),
            "opencode" => collect_opencode(&mut agent),
            "antigravity" => collect_antigravity(&mut agent),
            _ => {
                agent
                    .notes
                    .push("No usage quota provider is implemented for this agent yet.".into());
            }
        }
        agent.updated_at = updated_at.clone();
        agents.push(agent);
    }
    UsageSnapshot { agents, updated_at }
}

fn collect_antigravity(agent: &mut AgentUsage) {
    agent.source = "local".into();
    let has_local = dirs::home_dir().is_some_and(|h| {
        let root = h.join(".gemini");
        root.join("antigravity").exists() || root.join("antigravity-cli").exists()
    });
    if has_local {
        agent.notes.push(
            "Antigravity does not expose a subscription quota API; local conversation history was found."
                .into(),
        );
    } else {
        agent
            .notes
            .push("Antigravity does not expose a subscription quota API.".into());
    }
}

fn collect_claude(agent: &mut AgentUsage, env: &Env) {
    let (token, plan) = match load_claude_token(env) {
        Ok(v) => v,
        Err(err) => {
            agent.error = Some(err);
            return;
        }
    };
    agent.plan = plan;
    agent.source = "OAuth".into();
    let headers = vec![
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("anthropic-beta".to_string(), "oauth-2025-04-20".to_string()),
        ("User-Agent".to_string(), "claude-code/2.1.0".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    // This endpoint is not a documented API and may change or refuse.
    let value = match curl_json("https://api.anthropic.com/api/oauth/usage", &headers) {
        Ok(v) => v,
        Err(err) => {
            agent.error = Some(err);
            agent
                .notes
                .push("Run /usage inside Claude Code to see the limits there.".into());
            return;
        }
    };
    match parse_claude_usage(&value) {
        Ok((windows, notes)) => {
            agent.windows = windows;
            agent.notes.extend(notes);
        }
        Err(err) => agent.error = Some(err),
    }
}

fn load_claude_token(env: &Env) -> Result<(String, Option<String>), String> {
    let own_dir = env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    if own_dir.is_none()
        && let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
    {
        let token = token.trim();
        if !token.is_empty() {
            return Ok((token.to_string(), None));
        }
    }
    let home = dirs::home_dir().ok_or_else(|| "Could not resolve home directory".to_string())?;
    let root = own_dir
        .clone()
        .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
        .unwrap_or_else(|| home.join(".claude"));
    let path = root.join(".credentials.json");
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() <= 65_536
        && let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Some(found) = parse_claude_credentials(&value)
    {
        return Ok(found);
    }
    // The keychain entry belongs to the default account.
    #[cfg(target_os = "macos")]
    if own_dir.is_none() {
        if let Some(out) = run_cmd_timeout(
            "security",
            &[
                "find-generic-password",
                "-s",
                "Claude Code-credentials",
                "-w",
            ],
            None,
            Duration::from_secs(3),
        ) && out.status == 0
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Ok(value) = serde_json::from_str::<Value>(text.trim())
                && let Some(found) = parse_claude_credentials(&value)
            {
                return Ok(found);
            }
        }
    }
    Err("Claude credentials not found — sign in with Claude Code, then refresh".into())
}

fn parse_claude_credentials(value: &Value) -> Option<(String, Option<String>)> {
    let oauth = value
        .get("claudeAiOauth")
        .and_then(Value::as_object)
        .or_else(|| value.as_object())?;
    let token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let plan = oauth
        .get("subscriptionType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((token, plan))
}

fn parse_reset_epoch(value: Option<&Value>) -> Option<i64> {
    let raw = value?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|d| d.timestamp())
}

fn claude_window(label: &str, value: &Value) -> Option<UsageWindow> {
    let obj = value.as_object()?;
    let used = obj.get("utilization")?.as_f64()?;
    if used < 0.0 {
        return None;
    }
    Some(UsageWindow {
        label: label.to_string(),
        used_percent: used as f32,
        reset_at: parse_reset_epoch(obj.get("resets_at")),
        detail: None,
    })
}

/// Parse Anthropic's OAuth usage payload (5-hour, weekly, per-model weekly
/// quotas and extra usage credits).
pub fn parse_claude_usage(value: &Value) -> Result<(Vec<UsageWindow>, Vec<String>), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "Claude returned an invalid usage response".to_string())?;
    let mut windows: Vec<UsageWindow> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |w: UsageWindow| {
        if seen.insert(w.label.to_ascii_lowercase()) {
            windows.push(w);
        }
    };
    if let Some(v) = obj.get("five_hour").filter(|v| !v.is_null())
        && let Some(w) = claude_window("5-hour", v)
    {
        push(w);
    }
    if let Some(v) = obj.get("seven_day").filter(|v| !v.is_null())
        && let Some(w) = claude_window("Weekly", v)
    {
        push(w);
    }
    for (key, label) in [
        ("seven_day_opus", "Weekly · Opus"),
        ("seven_day_sonnet", "Weekly · Sonnet"),
    ] {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null())
            && let Some(w) = claude_window(label, v)
            && (w.used_percent > 0.0 || w.reset_at.is_some())
        {
            push(w);
        }
    }
    if let Some(entries) = obj.get("limits").and_then(Value::as_array) {
        for entry in entries {
            let Some(e) = entry.as_object() else {
                continue;
            };
            let Some(percent) = e.get("percent").and_then(Value::as_f64) else {
                continue;
            };
            let kind = e
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let model = e
                .get("scope")
                .and_then(|s| s.get("model"))
                .and_then(|m| m.get("display_name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let label = if let Some(model) = model {
                format!("Weekly · {model}")
            } else if kind.contains("session") || kind.contains("five_hour") {
                "5-hour".to_string()
            } else if kind.contains("weekly") || kind.contains("seven_day") {
                "Weekly".to_string()
            } else if kind.is_empty() {
                continue;
            } else {
                kind.replace('_', " ")
            };
            push(UsageWindow {
                label,
                used_percent: percent.max(0.0) as f32,
                reset_at: parse_reset_epoch(e.get("resets_at")),
                detail: None,
            });
        }
    }
    let mut notes = Vec::new();
    if let Some(extra) = obj.get("extra_usage").and_then(Value::as_object)
        && extra.get("is_enabled").and_then(Value::as_bool) == Some(true)
    {
        let limit = extra.get("monthly_limit").and_then(Value::as_f64);
        let used = extra.get("used_credits").and_then(Value::as_f64);
        let currency = extra
            .get("currency")
            .and_then(Value::as_str)
            .unwrap_or("USD");
        match (limit, used) {
            (Some(limit), Some(used)) => {
                let remaining = (limit - used).max(0.0);
                notes.push(format!(
                    "Extra usage: {remaining:.2} {currency} remaining ({used:.2} used / {limit:.2})"
                ));
            }
            (Some(limit), None) => {
                notes.push(format!("Extra usage: {limit:.2} {currency} monthly limit"));
            }
            _ => notes.push("Extra usage: enabled".into()),
        }
    }
    if windows.is_empty() && notes.is_empty() {
        return Err(
            "Claude returned no usage limits for this account (plan may not expose a usage dashboard)"
                .into(),
        );
    }
    Ok((windows, notes))
}

fn collect_codex(agent: &mut AgentUsage, command: &str, env: &Env) {
    agent.source = "Codex app-server".into();
    match run_codex_app_server(command, env, Duration::from_secs(8)) {
        Ok(value) => match parse_codex_usage(&value) {
            Ok((windows, notes, plan)) => {
                agent.windows = windows;
                agent.notes.extend(notes);
                agent.plan = plan;
            }
            Err(err) => agent.error = Some(err),
        },
        Err(err) => agent.error = Some(err),
    }
}

fn run_codex_app_server(command: &str, env: &Env, timeout: Duration) -> Result<Value, String> {
    let mut child = Command::new(command)
        .arg("app-server")
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| format!("Codex CLI '{command}' could not be started"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Codex app-server stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Codex app-server stdout unavailable".to_string())?;
    let (tx, rx) = mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let send = |stdin: &mut std::process::ChildStdin, msg: Value| -> Result<(), String> {
        let line = format!("{}\n", msg);
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|_| "Codex app-server connection closed".to_string())
    };
    let result = (|| -> Result<Value, String> {
        send(
            &mut stdin,
            json!({
                "method": "initialize",
                "id": 0,
                "params": {
                    "clientInfo": {
                        "name": "konsol",
                        "title": "Konsol",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| "Codex usage request timed out".to_string())?;
            let line = rx
                .recv_timeout(remaining)
                .map_err(|_| "Codex usage request timed out".to_string())?;
            let value: Value = serde_json::from_str(&line)
                .map_err(|_| "Codex returned an invalid usage response".to_string())?;
            match value.get("id").and_then(Value::as_u64) {
                Some(0) => {
                    if let Some(err) = value.get("error") {
                        return Err(codex_error_message(err));
                    }
                    send(&mut stdin, json!({"method": "initialized", "params": {}}))?;
                    send(
                        &mut stdin,
                        json!({"method": "account/rateLimits/read", "id": 1, "params": {}}),
                    )?;
                }
                Some(1) => {
                    if let Some(err) = value.get("error") {
                        return Err(codex_error_message(err));
                    }
                    return value
                        .get("result")
                        .cloned()
                        .ok_or_else(|| "Codex usage response is missing result".to_string());
                }
                _ => {}
            }
        }
    })();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    result
}

fn codex_error_message(error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let low = message.to_ascii_lowercase();
    if low.contains("auth") || low.contains("login") || low.contains("sign in") {
        "Codex is signed out — run codex login, then refresh".into()
    } else {
        format!(
            "Codex usage error: {}",
            message.chars().take(120).collect::<String>()
        )
    }
}

type ParsedCodexUsage = (Vec<UsageWindow>, Vec<String>, Option<String>);

/// Parse the result of Codex app-server `account/rateLimits/read`.
pub fn parse_codex_usage(value: &Value) -> Result<ParsedCodexUsage, String> {
    let rate_limits = value
        .get("rateLimits")
        .filter(|v| v.is_object())
        .or_else(|| {
            value
                .get("rateLimitsByLimitId")
                .and_then(|m| m.get("codex"))
        })
        .and_then(Value::as_object)
        .ok_or_else(|| "Codex returned no rate limit data".to_string())?;
    let mut windows = Vec::new();
    for (index, key) in ["primary", "secondary"].into_iter().enumerate() {
        let Some(window) = rate_limits.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used) = window
            .get("usedPercent")
            .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|n| n as f64)))
        else {
            continue;
        };
        let minutes = window
            .get("windowDurationMins")
            .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|n| n as f64)))
            .unwrap_or(if index == 0 { 300.0 } else { 10_080.0 });
        let reset_at = window
            .get("resetsAt")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|n| n as i64)));
        let label = if minutes >= 1_440.0 {
            "Weekly".to_string()
        } else if minutes >= 60.0 && (minutes % 60.0).abs() < 1.0 {
            format!("{}-hour", (minutes / 60.0) as i64)
        } else {
            format!("{minutes:.0}-minute")
        };
        windows.push(UsageWindow {
            label,
            used_percent: used.max(0.0) as f32,
            reset_at,
            detail: None,
        });
    }
    if windows.is_empty() {
        return Err("Codex returned no rate limit windows for this account".into());
    }
    let mut notes = Vec::new();
    if let Some(credits) = rate_limits.get("credits").and_then(Value::as_object) {
        let unlimited = credits.get("unlimited").and_then(Value::as_bool) == Some(true);
        let has_credits = credits.get("hasCredits").and_then(Value::as_bool) == Some(true);
        let balance = credits.get("balance").and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_f64().map(|n| format!("{n:.2}")))
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        });
        if unlimited {
            notes.push("Credits: unlimited".into());
        } else if let Some(balance) = balance.filter(|b| b != "0" && !b.is_empty()) {
            notes.push(format!("Credits: {balance} remaining"));
        } else if has_credits {
            notes.push("Credits available".into());
        }
    }
    let plan = rate_limits
        .get("planType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((windows, notes, plan))
}

fn curl_json(url: &str, headers: &[(String, String)]) -> Result<Value, String> {
    let mut config = String::new();
    for (k, v) in headers {
        let escaped = format!("{}: {}", k, v)
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        config.push_str(&format!("header = \"{escaped}\"\n"));
    }
    let out = run_cmd_timeout(
        "curl",
        &[
            "--silent",
            "--show-error",
            "--fail",
            "--max-time",
            "10",
            "--max-filesize",
            "1048576",
            "--proto",
            "=https",
            "--config",
            "-",
            url,
        ],
        Some(config.as_bytes()),
        Duration::from_secs(12),
    )
    .ok_or_else(|| "curl could not be started".to_string())?;
    if out.status != 0 {
        let msg = match out.status {
            6 | 7 => "network unavailable",
            22 => "request rejected (HTTP error; sign-in may have expired)",
            28 => "request timed out",
            _ => "request failed",
        };
        return Err(format!("Usage API {msg}"));
    }
    serde_json::from_slice(&out.stdout).map_err(|_| "Usage API returned invalid JSON".to_string())
}

struct CmdOutput {
    status: i32,
    stdout: Vec<u8>,
}

fn run_cmd_timeout(
    program: &str,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> Option<CmdOutput> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(data) = stdin_data {
        let mut stdin = child.stdin.take()?;
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut take = stdout.by_ref().take(1_048_576 + 1);
        let _ = take.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                return Some(CmdOutput {
                    status: status.code().unwrap_or(1),
                    stdout: out,
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

fn opencode_paths() -> (PathBuf, PathBuf) {
    let root = std::env::var_os("OPENCODE_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|p| PathBuf::from(p).join("opencode")))
        .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share").join("opencode")))
        .unwrap_or_else(|| PathBuf::from(".opencode"));
    (root.join("opencode.db"), root.join("auth.json"))
}

fn opencode_has_go_plan(auth_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(auth_path) else {
        return false;
    };
    if meta.len() > 65_536 {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(auth_path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    value
        .get("opencode-go")
        .and_then(|v| v.get("key"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

#[derive(Debug, Clone, Default)]
struct OpenCodeTotals {
    session_tokens: f64,
    session_cost: f64,
    week_tokens: f64,
    week_cost: f64,
    month_tokens: f64,
    month_cost: f64,
    session_earliest_ms: i64,
}

fn collect_opencode(agent: &mut AgentUsage) {
    agent.source = "local sessions".into();
    let (db_path, auth_path) = opencode_paths();
    if !db_path.is_file() {
        agent.error =
            Some("OpenCode local database not found — run OpenCode once, then refresh".into());
        return;
    }
    let has_go = opencode_has_go_plan(&auth_path);
    let totals = match query_opencode_totals(&db_path) {
        Ok(t) => t,
        Err(err) => {
            agent.error = Some(err);
            return;
        }
    };
    let local_line = format!(
        "Local tokens — 5h: {} · week: {} · month: {} (est. ${:.2} week)",
        format_tokens(totals.session_tokens),
        format_tokens(totals.week_tokens),
        format_tokens(totals.month_tokens),
        totals.week_cost
    );
    agent.notes.push(local_line);
    if has_go {
        agent.plan = Some("OpenCode Go".into());
        agent.source = "local Go estimate".into();
        let now_ms = Utc::now().timestamp_millis();
        let (_, week_end) = utc_week_bounds_ms(now_ms);
        let (_, month_end) = utc_month_bounds_ms(now_ms);
        let session_reset_ms = if totals.session_earliest_ms > 0 {
            totals.session_earliest_ms + 5 * 3600 * 1000
        } else {
            now_ms + 5 * 3600 * 1000
        };
        let windows = [
            ("5-hour", totals.session_cost, 12.0, session_reset_ms),
            ("Weekly", totals.week_cost, 30.0, week_end),
            ("Monthly", totals.month_cost, 60.0, month_end),
        ];
        for (label, cost, limit, reset_ms) in windows {
            agent.windows.push(UsageWindow {
                label: label.to_string(),
                used_percent: (cost / limit * 100.0).max(0.0) as f32,
                reset_at: Some(reset_ms / 1000),
                detail: Some(format!("${cost:.2} / ${limit:.0} local estimate")),
            });
        }
        agent.notes.push(
            "OpenCode Go limits use local cost estimates ($12 / $30 / $60); actual billing may differ."
                .into(),
        );
    } else {
        agent.notes.push(
            "OpenCode does not expose account quota here; showing local session usage. Sign in to OpenCode Go for 5-hour / weekly / monthly estimates."
                .into(),
        );
    }
}

fn query_opencode_totals(db_path: &Path) -> Result<OpenCodeTotals, String> {
    let now_ms = Utc::now().timestamp_millis();
    let session_start = now_ms - 5 * 3600 * 1000;
    let (week_start, _) = utc_week_bounds_ms(now_ms);
    let (month_start, _) = utc_month_bounds_ms(now_ms);
    let token_expr = "CAST(COALESCE(json_extract(data,'$.tokens.total'), COALESCE(json_extract(data,'$.tokens.input'),0)+COALESCE(json_extract(data,'$.tokens.output'),0)+COALESCE(json_extract(data,'$.tokens.reasoning'),0)+COALESCE(json_extract(data,'$.tokens.cache.read'),0)+COALESCE(json_extract(data,'$.tokens.cache.write'),0), 0) AS INTEGER)";
    let cost_expr = "COALESCE(CAST(json_extract(data,'$.cost') AS REAL), 0.0)";
    let select = format!(
        "SELECT COALESCE(SUM(CASE WHEN time_created >= {session_start} THEN {token_expr} ELSE 0 END),0),\
         COALESCE(SUM(CASE WHEN time_created >= {session_start} THEN {cost_expr} ELSE 0 END),0),\
         COALESCE(SUM(CASE WHEN time_created >= {week_start} THEN {token_expr} ELSE 0 END),0),\
         COALESCE(SUM(CASE WHEN time_created >= {week_start} THEN {cost_expr} ELSE 0 END),0),\
         COALESCE(SUM(CASE WHEN time_created >= {month_start} THEN {token_expr} ELSE 0 END),0),\
         COALESCE(SUM(CASE WHEN time_created >= {month_start} THEN {cost_expr} ELSE 0 END),0),\
         COALESCE(MIN(CASE WHEN time_created >= {session_start} THEN time_created END),0) \
         FROM {{table}} WHERE {{filter}} AND time_created >= {month_start} AND json_valid(data);"
    );
    let queries = [
        select
            .replace("{table}", "session_message")
            .replace("{filter}", "type = 'assistant'"),
        select
            .replace("{table}", "message")
            .replace("{filter}", "json_extract(data,'$.role') = 'assistant'"),
    ];
    let db = db_path.to_string_lossy().to_string();
    let sqlite_available =
        run_cmd_timeout("sqlite3", &["-version"], None, Duration::from_millis(1200));
    if sqlite_available.is_none() {
        return Err("sqlite3 CLI is required to read local OpenCode usage".into());
    }
    let mut last_err = "OpenCode local usage could not be read".to_string();
    for query in queries {
        let Some(out) = run_cmd_timeout(
            "sqlite3",
            &["-readonly", "-separator", "|", &db, &query],
            None,
            Duration::from_millis(2500),
        ) else {
            last_err = "OpenCode local database query timed out".into();
            continue;
        };
        if out.status != 0 {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() < 7 {
            continue;
        }
        let parse_f = |s: &str| s.trim().parse::<f64>().unwrap_or(0.0);
        return Ok(OpenCodeTotals {
            session_tokens: parse_f(parts[0]),
            session_cost: parse_f(parts[1]),
            week_tokens: parse_f(parts[2]),
            week_cost: parse_f(parts[3]),
            month_tokens: parse_f(parts[4]),
            month_cost: parse_f(parts[5]),
            session_earliest_ms: parts[6].trim().parse::<i64>().unwrap_or(0),
        });
    }
    Err(last_err)
}

fn utc_week_bounds_ms(now_ms: i64) -> (i64, i64) {
    let now = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Utc::now);
    let date = now.date_naive();
    let week_start_date =
        date - chrono::Duration::days(date.weekday().num_days_from_monday() as i64);
    let start = week_start_date
        .and_hms_opt(0, 0, 0)
        .map(|d| d.and_utc().timestamp_millis())
        .unwrap_or(now_ms);
    (start, start + 7 * 24 * 3600 * 1000)
}

fn utc_month_bounds_ms(now_ms: i64) -> (i64, i64) {
    let now = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Utc::now);
    let date = now.date_naive();
    let first = date.with_day(1).unwrap_or(date);
    let start = first
        .and_hms_opt(0, 0, 0)
        .map(|d| d.and_utc().timestamp_millis())
        .unwrap_or(now_ms);
    let (next_year, next_month) = if date.month() == 12 {
        (date.year() + 1, 1)
    } else {
        (date.year(), date.month() + 1)
    };
    let end = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc().timestamp_millis())
        .unwrap_or(start + 30 * 24 * 3600 * 1000);
    (start, end)
}

fn format_tokens(tokens: f64) -> String {
    if tokens >= 1_000_000.0 {
        format!("{:.1}M", tokens / 1_000_000.0)
    } else if tokens >= 1_000.0 {
        format!("{:.1}k", tokens / 1_000.0)
    } else {
        format!("{:.0}", tokens.max(0.0))
    }
}

/// Human-readable reset time for a Unix epoch timestamp.
pub fn reset_label(reset_at: Option<i64>) -> String {
    let Some(ts) = reset_at else {
        return String::new();
    };
    let now = Utc::now().timestamp();
    let diff = ts - now;
    if diff <= 0 {
        return "resetting".into();
    }
    if diff < 3600 {
        format!("resets in {}m", (diff + 59) / 60)
    } else if diff < 86_400 {
        format!("resets in {}h {:02}m", diff / 3600, (diff % 3600) / 60)
    } else {
        let dt = chrono::DateTime::from_timestamp(ts, 0)
            .map(|d| d.with_timezone(&chrono::Local))
            .unwrap_or_else(chrono::Local::now);
        format!("resets {}", dt.format("%a %d %b %H:%M"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_usage_parses_windows_models_and_extra_usage() {
        let value = json!({
            "five_hour": {"utilization": 42.5, "resets_at": "2026-12-21T15:00:00+00:00"},
            "seven_day": {"utilization": 31.0, "resets_at": "2026-12-27T15:00:00Z"},
            "seven_day_opus": {"utilization": 12.0, "resets_at": null},
            "seven_day_sonnet": {"utilization": 0, "resets_at": null},
            "limits": [
                {"kind": "weekly_scoped", "percent": 55, "resets_at": "2026-12-27T15:00:00Z",
                 "scope": {"model": {"display_name": "Fable"}}}
            ],
            "extra_usage": {"is_enabled": true, "monthly_limit": 20.0, "used_credits": 4.5, "currency": "USD"}
        });
        let (windows, notes) = parse_claude_usage(&value).unwrap();
        let labels: Vec<&str> = windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["5-hour", "Weekly", "Weekly · Opus", "Weekly · Fable"]
        );
        assert!((windows[0].used_percent - 42.5).abs() < 0.01);
        assert_eq!(windows[0].reset_at, Some(1_797_865_200));
        assert!(notes.iter().any(|n| n.contains("15.50 USD remaining")));
    }

    #[test]
    fn claude_usage_rejects_empty_dashboard() {
        let value = json!({
            "five_hour": null, "seven_day": null, "seven_day_opus": null,
            "seven_day_sonnet": null, "limits": []
        });
        let err = parse_claude_usage(&value).unwrap_err();
        assert!(err.contains("no usage limits"), "{err}");
    }

    #[test]
    fn codex_usage_parses_session_weekly_and_credits() {
        let value = json!({
            "rateLimits": {
                "primary": {"usedPercent": 0, "windowDurationMins": 300, "resetsAt": 1797843597},
                "secondary": {"usedPercent": 19, "windowDurationMins": 10080, "resetsAt": 1798321775},
                "credits": {"hasCredits": false, "unlimited": false, "balance": "0"},
                "planType": "plus"
            }
        });
        let (windows, notes, plan) = parse_codex_usage(&value).unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label, "5-hour");
        assert_eq!(windows[0].used_percent, 0.0);
        assert_eq!(windows[0].reset_at, Some(1797843597));
        assert_eq!(windows[1].label, "Weekly");
        assert_eq!(windows[1].used_percent, 19.0);
        assert_eq!(plan.as_deref(), Some("plus"));
        assert!(notes.is_empty());

        let credit_value = json!({
            "rateLimits": {
                "primary": {"usedPercent": 5, "windowDurationMins": 300, "resetsAt": 1},
                "secondary": {"usedPercent": 10, "windowDurationMins": 10080, "resetsAt": 2},
                "credits": {"hasCredits": true, "unlimited": false, "balance": "12.5"}
            }
        });
        let (_, notes, _) = parse_codex_usage(&credit_value).unwrap();
        assert!(notes.iter().any(|n| n.contains("12.5 remaining")));
    }

    #[test]
    fn claude_credentials_parse_oauth_file() {
        let value = json!({
            "claudeAiOauth": {"accessToken": "tok-123", "subscriptionType": "max"}
        });
        let (token, plan) = parse_claude_credentials(&value).unwrap();
        assert_eq!(token, "tok-123");
        assert_eq!(plan.as_deref(), Some("max"));
        assert!(parse_claude_credentials(&json!({"claudeAiOauth": {}})).is_none());
    }

    #[test]
    fn token_formatting_and_reset_labels() {
        assert_eq!(format_tokens(950.0), "950");
        assert_eq!(format_tokens(12_300.0), "12.3k");
        assert_eq!(format_tokens(2_500_000.0), "2.5M");
        assert_eq!(reset_label(None), "");
        assert_eq!(reset_label(Some(0)), "resetting");
        let future = Utc::now().timestamp() + 120;
        let label = reset_label(Some(future));
        assert!(label.starts_with("resets in "), "{label}");
    }
}

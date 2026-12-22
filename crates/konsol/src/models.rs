//! Live, non-blocking model discovery for coding agent CLIs
//! (`opencode`, `codex`, `claude`, `antigravity` / `agy`).
//!
//! Each provider is queried via its native CLI or local cache/settings file
//! with strict timeouts, falling back cleanly to always-current aliases or
//! configured defaults when a CLI is absent or offline.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::config::default_models_for_agent;

/// Result of a dynamic model discovery pass for one agent preset.
#[derive(Debug, Clone)]
pub struct DiscoveredModels {
    pub models: Vec<String>,
    pub source: String,
}

/// Strip ANSI escape sequences from CLI stdout before parsing model names.
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            } else if chars.peek() == Some(&']') {
                chars.next();
                while let Some(ch) = chars.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn push_unique(out: &mut Vec<String>, seen: &mut HashSet<String>, candidate: &str) {
    let trimmed = candidate.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() || trimmed == "default" {
        return;
    }
    if seen.insert(trimmed.to_string()) {
        out.push(trimmed.to_string());
    }
}

fn opencode_model_tier(model: &str) -> u8 {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("opencode/") {
        0
    } else if lower.starts_with("opencode-go/") || lower.starts_with("go/") {
        1
    } else {
        2
    }
}

/// Parse `opencode models` stdout (one `provider/model` identifier per line).
/// Prioritises native `opencode/*` and `opencode-go/*` models at the top while
/// preserving original relative order within each tier.
pub(crate) fn parse_opencode_models_output(raw: &str) -> Vec<String> {
    let clean = strip_ansi(raw);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Usage")
            || trimmed.starts_with("Error")
            || trimmed.starts_with("INFO")
            || trimmed.starts_with("WARN")
        {
            continue;
        }
        // `opencode models` prints `provider/model` (possibly followed by metadata columns).
        if let Some(first) = trimmed.split_whitespace().next()
            && first.contains('/')
            && !first.starts_with("http")
            && !first.starts_with('/')
            && first.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | ':' | '@')
            })
        {
            push_unique(&mut out, &mut seen, first);
        }
    }
    out.sort_by_key(|m| opencode_model_tier(m));
    out
}

/// Parse `~/.codex/models_cache.json` (`.models[].slug`).
pub(crate) fn parse_codex_models_cache(json_text: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(arr) = val.get("models").and_then(Value::as_array) {
        for item in arr {
            // Skip explicitly hidden models when visibility field is present.
            if item
                .get("visibility")
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("hide") || v.eq_ignore_ascii_case("hidden"))
            {
                continue;
            }
            let slug = item
                .get("slug")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("model"))
                .and_then(Value::as_str);
            if let Some(s) = slug {
                push_unique(&mut out, &mut seen, s);
            }
        }
    }
    out
}

/// Parse `agy models --json` or plain `agy models` stdout.
pub(crate) fn parse_antigravity_models_output(raw: &str) -> Vec<String> {
    let clean = strip_ansi(raw);
    let trimmed = clean.trim();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // JSON array or {"models": [...]} output
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let items = val
            .as_array()
            .or_else(|| val.get("models").and_then(Value::as_array));
        if let Some(arr) = items {
            for item in arr {
                if let Some(s) = item.as_str() {
                    push_unique(&mut out, &mut seen, s);
                } else if let Some(s) = item
                    .get("id")
                    .or_else(|| item.get("slug"))
                    .or_else(|| item.get("name"))
                    .or_else(|| item.get("model"))
                    .and_then(Value::as_str)
                {
                    push_unique(&mut out, &mut seen, s);
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    // Plain-text table / list fallback
    for line in clean.lines() {
        let line = line.trim().trim_start_matches(['*', '-', '•', '▸']).trim();
        if line.is_empty()
            || line.starts_with("MODEL")
            || line.starts_with("Available")
            || line.starts_with("Usage")
            || line.starts_with("─")
            || line.starts_with("---")
        {
            continue;
        }
        if let Some(first) = line.split_whitespace().next()
            && first.len() >= 3
            && (first.contains('-') || first.contains('/'))
            && first
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        {
            push_unique(&mut out, &mut seen, first);
        }
    }
    out
}

/// Parse `~/.claude/settings.json` for configured/custom Claude models.
pub(crate) fn parse_claude_settings_models(json_text: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(m) = val.get("model").and_then(Value::as_str) {
        push_unique(&mut out, &mut seen, m);
    }
    if let Some(arr) = val.get("availableModels").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                push_unique(&mut out, &mut seen, s);
            }
        }
    }
    if let Some(env_obj) = val.get("env").and_then(Value::as_object) {
        for key in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        ] {
            if let Some(m) = env_obj.get(key).and_then(Value::as_str) {
                push_unique(&mut out, &mut seen, m);
            }
        }
    }
    out
}

async fn run_cli_capture(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let fut = cmd.output();
    let out = tokio::time::timeout(timeout, fut).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Discover live models for `agent_name` asynchronously (never blocks the UI loop).
pub async fn discover_models(agent_name: &str, resolved_cmd: &str) -> DiscoveredModels {
    let home = dirs::home_dir();
    match agent_name.trim().to_ascii_lowercase().as_str() {
        "opencode" => {
            let cmd = if resolved_cmd.trim().is_empty() {
                "opencode"
            } else {
                resolved_cmd
            };
            if let Some(stdout) = run_cli_capture(cmd, &["models"], Duration::from_secs(6)).await {
                let parsed = parse_opencode_models_output(&stdout);
                if !parsed.is_empty() {
                    return DiscoveredModels {
                        models: parsed,
                        source: "opencode models (live)".to_string(),
                    };
                }
            }
            DiscoveredModels {
                models: default_models_for_agent("opencode"),
                source: "built-in defaults".to_string(),
            }
        }
        "codex" => {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            let mut source = String::new();

            // 1. Read `~/.codex/config.toml` pinned model first (if any).
            if let Some(ref h) = home {
                let cfg_path = h.join(".codex").join("config.toml");
                if let Ok(text) = std::fs::read_to_string(&cfg_path)
                    && let Ok(val) = toml::from_str::<toml::Value>(&text)
                    && let Some(m) = val.get("model").and_then(toml::Value::as_str)
                {
                    push_unique(&mut out, &mut seen, m);
                }
                // 2. Read `~/.codex/models_cache.json` (synced live catalog).
                let cache_path = h.join(".codex").join("models_cache.json");
                if let Ok(text) = std::fs::read_to_string(&cache_path) {
                    let cached = parse_codex_models_cache(&text);
                    if !cached.is_empty() {
                        for m in cached {
                            push_unique(&mut out, &mut seen, &m);
                        }
                        source = "~/.codex/models_cache.json (live)".to_string();
                    }
                }
            }
            // 3. Fallback: try `codex debug models` if cache wasn't found.
            if out.is_empty() {
                let cmd = if resolved_cmd.trim().is_empty() {
                    "codex"
                } else {
                    resolved_cmd
                };
                if let Some(stdout) =
                    run_cli_capture(cmd, &["debug", "models"], Duration::from_secs(5)).await
                {
                    let parsed = parse_codex_models_cache(&stdout);
                    if !parsed.is_empty() {
                        for m in parsed {
                            push_unique(&mut out, &mut seen, &m);
                        }
                        source = "codex debug models (live)".to_string();
                    }
                }
            }
            if out.is_empty() {
                DiscoveredModels {
                    models: default_models_for_agent("codex"),
                    source: "built-in defaults".to_string(),
                }
            } else {
                DiscoveredModels {
                    models: out,
                    source: if source.is_empty() {
                        "~/.codex/config.toml".to_string()
                    } else {
                        source
                    },
                }
            }
        }
        "claude" => {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            let mut has_user_settings = false;

            // Official always-current Claude Code dynamic aliases first
            // (resolved by Claude Code to the newest release automatically).
            for alias in [
                "fable",
                "opus",
                "sonnet",
                "haiku",
                "opusplan",
                "opus[1m]",
                "sonnet[1m]",
                "best",
            ] {
                push_unique(&mut out, &mut seen, alias);
            }
            // Dynamically read `~/.claude/settings.json` for configured/custom models.
            if let Some(ref h) = home {
                let settings_path = h.join(".claude").join("settings.json");
                if let Ok(text) = std::fs::read_to_string(&settings_path) {
                    let found = parse_claude_settings_models(&text);
                    if !found.is_empty() {
                        has_user_settings = true;
                        for m in found {
                            push_unique(&mut out, &mut seen, &m);
                        }
                    }
                }
            }
            for env_key in [
                "ANTHROPIC_MODEL",
                "ANTHROPIC_DEFAULT_FABLE_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            ] {
                if let Ok(v) = std::env::var(env_key)
                    && !v.trim().is_empty()
                {
                    has_user_settings = true;
                    push_unique(&mut out, &mut seen, &v);
                }
            }
            DiscoveredModels {
                models: out,
                source: if has_user_settings {
                    "Claude aliases + ~/.claude/settings.json".to_string()
                } else {
                    "Claude dynamic aliases (always latest)".to_string()
                },
            }
        }
        "antigravity" | "agy" => {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            let mut source = String::new();
            let cmd = if resolved_cmd.trim().is_empty() {
                "agy"
            } else {
                resolved_cmd
            };

            if let Some(stdout) =
                run_cli_capture(cmd, &["models", "--json"], Duration::from_secs(6)).await
            {
                let parsed = parse_antigravity_models_output(&stdout);
                if !parsed.is_empty() {
                    for m in parsed {
                        push_unique(&mut out, &mut seen, &m);
                    }
                    source = "agy models (live)".to_string();
                }
            }
            if out.is_empty()
                && let Some(stdout) =
                    run_cli_capture(cmd, &["models"], Duration::from_secs(6)).await
            {
                let parsed = parse_antigravity_models_output(&stdout);
                if !parsed.is_empty() {
                    for m in parsed {
                        push_unique(&mut out, &mut seen, &m);
                    }
                    source = "agy models (live)".to_string();
                }
            }
            // Also include any model pinned in `~/.gemini/antigravity-cli/settings.json`.
            if let Some(ref h) = home {
                let settings = h
                    .join(".gemini")
                    .join("antigravity-cli")
                    .join("settings.json");
                if let Ok(text) = std::fs::read_to_string(&settings)
                    && let Ok(val) = serde_json::from_str::<Value>(&text)
                    && let Some(m) = val.get("model").and_then(Value::as_str)
                {
                    push_unique(&mut out, &mut seen, m);
                }
            }
            if out.is_empty() {
                DiscoveredModels {
                    models: default_models_for_agent("antigravity"),
                    source: "built-in defaults".to_string(),
                }
            } else {
                DiscoveredModels {
                    models: out,
                    source: if source.is_empty() {
                        "~/.gemini/antigravity-cli/settings.json".to_string()
                    } else {
                        source
                    },
                }
            }
        }
        other => DiscoveredModels {
            models: default_models_for_agent(other),
            source: "config defaults".to_string(),
        },
    }
}

/// Safely merge Konsol's Streamable HTTP MCP endpoint into Antigravity's
/// `mcp_config.json` (`~/.gemini/config/mcp_config.json`) without disturbing
/// any existing user-configured MCP servers.
pub fn upsert_antigravity_mcp_config(path: &Path, mcp_url: &str) -> std::io::Result<()> {
    let mut root: Value = if path.exists() {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if !root.is_object() {
        root = serde_json::json!({});
    }
    let servers = root
        .as_object_mut()
        .expect("root is object")
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    if !servers.is_object() {
        *servers = serde_json::json!({});
    }
    let already_same = servers
        .get("konsol")
        .and_then(|k| k.get("url"))
        .and_then(Value::as_str)
        == Some(mcp_url);
    if already_same {
        return Ok(());
    }
    servers
        .as_object_mut()
        .expect("mcpServers is object")
        .insert(
            "konsol".to_string(),
            serde_json::json!({
                "url": mcp_url,
            }),
        );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    std::fs::write(&tmp, serialized)?;
    std::fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Remove Konsol's `konsol` MCP entry from Antigravity's shared
/// `mcp_config.json` while preserving every other user-configured server.
pub fn remove_antigravity_mcp_config(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)?;
    let mut root: Value = serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}));
    if !root.is_object() {
        root = serde_json::json!({});
    }
    let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    if servers.remove("konsol").is_none() {
        return Ok(());
    }
    let tmp = path.with_extension("json.tmp");
    let serialized = serde_json::to_string_pretty(&root).unwrap_or_default();
    std::fs::write(&tmp, serialized)?;
    std::fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_opencode_models_and_strips_ansi() {
        let raw = "\x1b[32manthropic/claude-sonnet-4-6\x1b[0m\nllmgateway-providers/qwen4\nopencode-go/gpt-6-luna\nopencode/big-pickle\nopenai/gpt-5.4  (context 200k)\ngoogle/gemini-3-pro\nUsage: opencode models\n";
        let got = parse_opencode_models_output(raw);
        assert_eq!(
            got,
            vec![
                "opencode/big-pickle",
                "opencode-go/gpt-6-luna",
                "anthropic/claude-sonnet-4-6",
                "llmgateway-providers/qwen4",
                "openai/gpt-5.4",
                "google/gemini-3-pro",
            ]
        );
    }

    #[test]
    fn parses_codex_models_cache_skipping_hidden() {
        let raw = r#"{
            "models": [
                {"slug": "gpt-5.4", "visibility": "list"},
                {"slug": "internal-hidden", "visibility": "hide"},
                {"slug": "gpt-5.3-codex"}
            ]
        }"#;
        assert_eq!(
            parse_codex_models_cache(raw),
            vec!["gpt-5.4", "gpt-5.3-codex"]
        );
    }

    #[test]
    fn parses_antigravity_json_and_plain_models() {
        let json_out = r#"{"models":[{"id":"gemini-4-neon"},{"id":"gemini-3-pro"}]}"#;
        assert_eq!(
            parse_antigravity_models_output(json_out),
            vec!["gemini-4-neon", "gemini-3-pro"]
        );
        let plain =
            "MODEL           DESCRIPTION\n---\n- gemini-4-neon  Latest\n* gemini-3-flash Fast\n";
        assert_eq!(
            parse_antigravity_models_output(plain),
            vec!["gemini-4-neon", "gemini-3-flash"]
        );
    }

    #[test]
    fn parses_claude_settings_models() {
        let raw = r#"{
            "model": "claude-opus-5",
            "env": {"ANTHROPIC_DEFAULT_SONNET_MODEL": "claude-sonnet-5"}
        }"#;
        assert_eq!(
            parse_claude_settings_models(raw),
            vec!["claude-opus-5", "claude-sonnet-5"]
        );
    }

    #[test]
    fn upserts_antigravity_mcp_config_preserving_existing_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mcp_config.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"other":{"command":"echo","args":["hi"]}}}"#,
        )
        .unwrap();
        upsert_antigravity_mcp_config(&path, "http://127.0.0.1:7777/mcp").unwrap();
        let val: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["mcpServers"]["other"]["command"], "echo");
        assert_eq!(
            val["mcpServers"]["konsol"]["url"],
            "http://127.0.0.1:7777/mcp"
        );
    }
    #[test]
    fn removes_antigravity_mcp_config_entry_preserving_others() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mcp_config.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"other":{"command":"echo"},"konsol":{"url":"http://x/mcp?task=t&token=dead"}}}"#,
        )
        .unwrap();
        remove_antigravity_mcp_config(&path).unwrap();
        let val: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val["mcpServers"].get("konsol").is_none());
        assert_eq!(val["mcpServers"]["other"]["command"], "echo");
    }
}

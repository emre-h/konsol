//! Configuration, state directory and instance discovery.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use konsol_core::{PermissionPolicy, RuntimeKind, expand_tilde};
use serde::{Deserialize, Serialize};

use crate::features::FeaturesConfig;

/// How Konsol automatically registers its per-task MCP server on PTY agent CLIs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpInjectMode {
    /// Do not pass extra flags/env beyond `KONSOL_MCP_URL`.
    #[default]
    None,
    /// Write a per-tab temporary MCP JSON file and pass `--mcp-config <path>` (Claude Code).
    ClaudeConfig,
    /// Pass `-c mcp_servers.konsol.url="<url>"` (OpenAI Codex CLI).
    CodexFlag,
    /// Set `OPENCODE_CONFIG_CONTENT` JSON env with `mcp.konsol` (OpenCode).
    OpenCodeEnv,
    /// Upsert `mcpServers.konsol` in `~/.gemini/config/mcp_config.json` (Antigravity CLI / `agy`).
    AntigravityConfig,
    /// Only inject `KONSOL_MCP_URL` / `KONSOL_HOOK_URL` environment variables.
    EnvOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub mcp: McpConfig,
    pub ui: UiConfig,
    /// Agent preset used for prompt tasks when none is specified.
    pub default_agent: String,
    /// Default runtime driver for prompt tasks: `auto` (ACP when available, else PTY), `acp` or `pty`.
    pub default_runtime: RuntimeKind,
    /// Default ACP permission policy for tasks without an explicit role/policy.
    pub default_permission_policy: PermissionPolicy,
    /// Global Auto mode (default on): ACP permission requests are approved
    /// automatically without prompting the user unless they are critical
    /// (home/root deletion, git push, sudo, production deploys). ReadOnly tasks
    /// remain read-only; turn this off to fall back to policy-driven prompts.
    pub auto_mode: bool,
    /// Persistent "Always allow" rules keyed by `<kind>:<tool_name>`.
    #[serde(default)]
    pub always_allow_rules: Vec<String>,
    /// Shell program; defaults to `$SHELL` or `/bin/sh`.
    pub default_shell: Option<String>,
    /// Root directory for git worktrees (default `~/.konsol/worktrees`).
    pub worktree_root: Option<String>,
    /// Scrollback capacity per terminal.
    pub scrollback_lines: usize,
    /// A task becomes `waiting` after its terminal has been silent this long.
    pub idle_after_ms: u64,
    /// Append a short Konsol/MCP footer to agent task prompts so workers can
    /// report status and message other agents.
    pub inject_agent_context: bool,
    /// Queued follow-up prompts are delivered after the terminal has been
    /// silent for this many milliseconds.
    pub queue_idle_ms: u64,
    /// When a delegated child task finishes, queue a wake-up prompt on its
    /// parent task (in addition to posting the result to the parent's inbox).
    pub auto_wake_parent: bool,
    /// Automatically run `verify_cmd` before marking a task `done`.
    pub auto_verify: bool,
    /// Default max automatic retry prompts when `verify_cmd` fails.
    pub max_verify_retries: u32,
    /// Hard timeout for `verify_cmd` runs (task gates and merge verification).
    pub verify_timeout_secs: u64,
    /// Maximum concurrently working tasks. Idle/waiting tasks and parents that
    /// wait for unfinished children do not occupy a slot. Additional tasks stay
    /// queued until a slot frees; 0 means unlimited.
    pub max_concurrent_tasks: usize,
    /// Persist tasks, worktrees, messages and ACP session ids under the state dir.
    pub persist_state: bool,
    pub features: FeaturesConfig,
    pub agents: BTreeMap<String, AgentConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mcp: McpConfig::default(),
            ui: UiConfig::default(),
            default_agent: "opencode".to_string(),
            default_runtime: RuntimeKind::Auto,
            default_permission_policy: PermissionPolicy::AutoInWorktree,
            auto_mode: true,
            always_allow_rules: Vec::new(),
            default_shell: None,
            worktree_root: None,
            scrollback_lines: 5000,
            idle_after_ms: 8000,
            inject_agent_context: true,
            queue_idle_ms: 1500,
            auto_wake_parent: true,
            auto_verify: true,
            max_verify_retries: 2,
            verify_timeout_secs: 120,
            max_concurrent_tasks: 8,
            persist_state: true,
            features: FeaturesConfig::default(),
            agents: default_agents(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            host: "127.0.0.1".to_string(),
            port: 7777,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub left_width: u16,
    pub right_width: u16,
    /// Seed new tabs with the default widgets.
    pub default_panels: bool,
    /// Close a user-opened shell/agent tab automatically when its process exits.
    pub close_shell_on_exit: bool,
    /// Close orchestration task tabs automatically when their process exits.
    /// Off by default so finished threads stay open for review.
    pub close_task_tabs_on_exit: bool,
    /// Accent color for UI borders, focus highlights, and active elements
    /// (preset name like "blue", "cyan", "orange", "purple", "green", "rose",
    /// "amber", "mono", or a custom `#RRGGBB` hex string).
    pub accent: String,
    /// Navigation / chrome background color (`#RRGGBB`): top bar, footer and
    /// sidebar panels (defaults to the built-in dark slate `#131822`).
    pub nav_color: String,
    /// General app + terminal background color (`#RRGGBB`, defaults to `#0D1017`).
    pub bg_color: String,
    /// What the terminal around Konsol can show: "auto", "truecolor", "256"
    /// or "16".
    pub colors: String,
    /// Colors saved in the color picker (`#RRGGBB`).
    pub custom_colors: Vec<String>,
    /// Show total CPU / RAM / GPU usage and per-task process stats.
    #[serde(default = "default_show_system_stats")]
    pub show_system_stats: bool,
    /// Show the Usage button at the far right of the Action Ribbon.
    #[serde(default = "default_show_usage_button")]
    pub show_usage_button: bool,
}

fn default_show_system_stats() -> bool {
    true
}

fn default_show_usage_button() -> bool {
    true
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            left_width: 26,
            right_width: 30,
            default_panels: true,
            close_shell_on_exit: true,
            close_task_tabs_on_exit: false,
            accent: "blue".to_string(),
            nav_color: "#131822".to_string(),
            bg_color: "#0D1017".to_string(),
            colors: "auto".to_string(),
            custom_colors: Vec::new(),
            show_system_stats: true,
            show_usage_button: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct AgentConfig {
    /// Executable to run in PTY mode. Empty (or "shell") means the user's shell.
    pub command: String,
    pub args: Vec<String>,
    /// Wait this long after spawning before typing a task prompt in PTY mode.
    pub startup_delay_ms: u64,
    pub description: String,
    /// Preferred runtime driver for prompt tasks using this preset.
    pub runtime: RuntimeKind,
    /// Executable to run in ACP mode (e.g. `opencode`, `claude-agent-acp`, `codex-acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_command: Option<String>,
    /// Arguments passed to `acp_command` (e.g. `["acp"]` for `opencode acp`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acp_args: Vec<String>,
    /// How Konsol injects its per-task MCP server into PTY launches.
    pub mcp_inject: McpInjectMode,
    /// Optional regex waited for on the PTY screen before typing the initial prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_pattern: Option<String>,
    /// Curated models offered in the Orchestration model picker for this agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// The agent this one is a profile of, such as `claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Agent that starts new tasks while this one's plan is used up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Environment variables for the agent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl AgentConfig {
    pub fn is_shell_like(&self) -> bool {
        let c = self.command.trim();
        c.is_empty() || c == "shell"
    }
}

/// Built-in curated model presets per agent, also used as a fallback when an
/// existing user `config.toml` does not specify `models = [...]`.
pub fn default_models_for_agent(agent: &str) -> Vec<String> {
    match agent.trim().to_ascii_lowercase().as_str() {
        "opencode" => vec![
            "anthropic/claude-sonnet-5-6".to_string(),
            "anthropic/claude-opus-5-6".to_string(),
            "openai/gpt-6.3-astra".to_string(),
            "google/gemini-2.5-pro".to_string(),
        ],
        "claude" => vec![
            "fable".to_string(),
            "opus".to_string(),
            "sonnet".to_string(),
            "haiku".to_string(),
            "opusplan".to_string(),
            "opus[1m]".to_string(),
            "sonnet[1m]".to_string(),
            "best".to_string(),
        ],
        "codex" => vec![
            "gpt-6.3-astra".to_string(),
            "gpt-6.2-sol".to_string(),
            "gpt-6.1-terra".to_string(),
            "gpt-6-luna".to_string(),
        ],
        "antigravity" | "agy" => vec![
            "gemini-4-neon-high".to_string(),
            "gemini-4-carbon-high".to_string(),
            "gemini-helium-high".to_string(),
            "gemini-4-hydrogen-high".to_string(),
            "claude-opus-5-5-high".to_string(),
            "claude-sonnet-5-5-high".to_string(),
        ],
        _ => Vec::new(),
    }
}

fn default_agents() -> BTreeMap<String, AgentConfig> {
    let mut agents = BTreeMap::new();
    agents.insert(
        "shell".to_string(),
        AgentConfig {
            command: String::new(),
            args: Vec::new(),
            startup_delay_ms: 0,
            description: "System shell".to_string(),
            runtime: RuntimeKind::Pty,
            acp_command: None,
            acp_args: Vec::new(),
            mcp_inject: McpInjectMode::None,
            ready_pattern: None,
            models: Vec::new(),
            ..Default::default()
        },
    );
    agents.insert(
        "opencode".to_string(),
        AgentConfig {
            command: "opencode".to_string(),
            args: Vec::new(),
            startup_delay_ms: 1800,
            description: "OpenCode coding agent".to_string(),
            runtime: RuntimeKind::Auto,
            acp_command: Some("opencode".to_string()),
            acp_args: vec!["acp".to_string()],
            mcp_inject: McpInjectMode::OpenCodeEnv,
            ready_pattern: None,
            models: default_models_for_agent("opencode"),
            ..Default::default()
        },
    );
    agents.insert(
        "claude".to_string(),
        AgentConfig {
            command: "claude".to_string(),
            args: Vec::new(),
            startup_delay_ms: 1500,
            description: "Claude Code".to_string(),
            runtime: RuntimeKind::Auto,
            acp_command: Some("claude-agent-acp".to_string()),
            acp_args: Vec::new(),
            mcp_inject: McpInjectMode::ClaudeConfig,
            ready_pattern: None,
            models: default_models_for_agent("claude"),
            ..Default::default()
        },
    );
    agents.insert(
        "codex".to_string(),
        AgentConfig {
            command: "codex".to_string(),
            args: Vec::new(),
            startup_delay_ms: 1500,
            description: "OpenAI Codex CLI".to_string(),
            runtime: RuntimeKind::Auto,
            acp_command: Some("codex-acp".to_string()),
            acp_args: Vec::new(),
            mcp_inject: McpInjectMode::CodexFlag,
            ready_pattern: None,
            models: default_models_for_agent("codex"),
            ..Default::default()
        },
    );
    agents.insert(
        "antigravity".to_string(),
        AgentConfig {
            command: "agy".to_string(),
            args: Vec::new(),
            startup_delay_ms: 1800,
            description: "Google Antigravity CLI (agy)".to_string(),
            runtime: RuntimeKind::Auto,
            acp_command: Some("agy".to_string()),
            acp_args: vec!["acp".to_string()],
            mcp_inject: McpInjectMode::AntigravityConfig,
            ready_pattern: None,
            models: default_models_for_agent("antigravity"),
            ..Default::default()
        },
    );
    agents
}

impl Config {
    pub fn path() -> Result<PathBuf> {
        let base = dirs::config_dir()
            .ok_or_else(|| anyhow::anyhow!("cannot determine config directory"))?;
        Ok(base.join("konsol").join("config.toml"))
    }

    /// Load `~/.config/konsol/config.toml`, creating it with defaults first
    /// if it does not exist yet.
    pub fn load_or_init() -> Result<(Self, PathBuf)> {
        let path = Self::path()?;
        if !path.exists() {
            let cfg = Config::default();
            cfg.save_to(&path)?;
            return Ok((cfg, path));
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("invalid config at {}", path.display()))?;
        WRITTEN.note(&path, serde_json::to_value(&cfg)?);
        cfg.hydrate_builtin_agent_defaults();
        Ok((cfg, path))
    }

    /// Backfill built-in `acp_command`, `acp_args`, `mcp_inject`, and fallback
    /// `models` for standard agent presets when loading an older `config.toml`
    /// that was written before those fields existed.
    pub fn hydrate_builtin_agent_defaults(&mut self) {
        let builtins = default_agents();
        for (name, builtin) in builtins {
            if let Some(existing) = self.agents.get_mut(&name) {
                if existing.acp_command.is_none() && builtin.acp_command.is_some() {
                    existing.acp_command = builtin.acp_command;
                    if existing.acp_args.is_empty() {
                        existing.acp_args = builtin.acp_args;
                    }
                }
                if matches!(
                    existing.mcp_inject,
                    McpInjectMode::None | McpInjectMode::EnvOnly
                ) && builtin.mcp_inject != McpInjectMode::None
                    && builtin.mcp_inject != McpInjectMode::EnvOnly
                {
                    existing.mcp_inject = builtin.mcp_inject;
                }
                if existing.models.is_empty() && !builtin.models.is_empty() {
                    existing.models = builtin.models;
                }
            }
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        // Another running Konsol may have changed other settings.
        let read = || {
            let text = fs::read_to_string(path).ok()?;
            let config: Config = toml::from_str(&text).ok()?;
            serde_json::to_value(config).ok()
        };
        WRITTEN.commit(path, serde_json::to_value(self)?, read, |merged| {
            // In the order of the fields.
            let merged: Config = serde_json::from_value(merged.clone())?;
            let text = toml::to_string_pretty(&merged)?;
            fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
        })
    }

    pub fn shell(&self) -> String {
        self.default_shell
            .clone()
            // Tests type into shells; never use (and pollute) the user's own.
            .or_else(|| (!cfg!(test)).then(|| std::env::var("SHELL").ok()).flatten())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_string())
    }

    pub fn worktree_root(&self) -> PathBuf {
        match &self.worktree_root {
            Some(raw) if !raw.trim().is_empty() => expand_tilde(raw.trim()),
            _ => konsol_home_dir().join("worktrees"),
        }
    }
}

/// Settings as this process last read or wrote them.
static WRITTEN: std::sync::LazyLock<crate::shared::Shared> =
    std::sync::LazyLock::new(Default::default);

/// Universal user home data directory (`~/.konsol`, overridable via `KONSOL_HOME`).
/// Holds persistent cross-directory assets such as saved Orchestrations and git worktrees.
pub fn konsol_home_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("KONSOL_HOME") {
        return PathBuf::from(dir);
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".konsol");
    }
    PathBuf::from(".konsol")
}

/// Universal directory holding saved Orchestration definitions (`~/.konsol/orchestrations`).
pub fn orchestrations_dir() -> PathBuf {
    konsol_home_dir().join("orchestrations")
}

/// Directory holding the instance file and logs.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("KONSOL_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".local").join("state").join("konsol");
    }
    PathBuf::from(".konsol-state")
}

/// Information about the running instance, written to `instance.json` so CLI
/// helpers (`konsol mcp-url`, `konsol mcp-bridge`) can find the MCP endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceInfo {
    pub pid: u32,
    pub url: Option<String>,
    pub port: Option<u16>,
    pub cwd: String,
    pub version: String,
    pub started_at: String,
    /// Session operator token used by the local CLI bridge for unscoped MCP
    /// requests. Never injected into agent environments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_token: Option<String>,
}

impl InstanceInfo {
    pub fn path() -> Result<PathBuf> {
        Ok(state_dir().join("instance.json"))
    }

    pub fn write(&self) -> Result<()> {
        self.write_to(&Self::path()?)
    }

    pub fn write_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(self)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Open with owner-only mode in one step, then fchmod the open
            // handle so even a pre-existing wider file is tightened without a
            // path-based TOCTOU window.
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(data.as_bytes())?;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        {
            fs::write(path, data)?;
        }
        Ok(())
    }

    pub fn read() -> Result<Self> {
        let path = Self::path()?;
        let text = fs::read_to_string(&path)
            .with_context(|| format!("no running konsol instance found at {}", path.display()))?;
        serde_json::from_str(&text).context("invalid instance file")
    }

    pub fn remove() {
        if let Ok(path) = Self::path() {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_through_toml() {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.mcp.port, 7777);
        assert_eq!(parsed.agents.len(), 5);
        assert!(parsed.agents["claude"].command == "claude");
        assert!(parsed.agents["shell"].is_shell_like());
        assert_eq!(parsed.default_agent, "opencode");
    }

    #[test]
    fn partial_config_uses_defaults() {
        let cfg: Config = toml::from_str("[ui]\nleft_width = 30\n").unwrap();
        assert_eq!(cfg.ui.left_width, 30);
        assert_eq!(cfg.ui.right_width, 30);
        assert!(cfg.mcp.enabled);
    }

    #[test]
    fn legacy_config_hydrates_builtin_acp_and_mcp_inject() {
        let legacy = r#"
default_agent = "opencode"

[agents.opencode]
command = "opencode"
args = []
startup_delay_ms = 1800
description = "OpenCode coding agent"

[agents.claude]
command = "claude"
args = []
startup_delay_ms = 1500
description = "Claude Code"

[agents.codex]
command = "codex"
args = []
startup_delay_ms = 1500
description = "OpenAI Codex CLI"

[agents.antigravity]
command = "antigravity"
args = []
startup_delay_ms = 1800
description = "Google Antigravity agent"
"#;
        let mut cfg: Config = toml::from_str(legacy).unwrap();
        cfg.hydrate_builtin_agent_defaults();
        assert_eq!(
            cfg.agents["opencode"].acp_command.as_deref(),
            Some("opencode")
        );
        assert_eq!(cfg.agents["opencode"].acp_args, vec!["acp"]);
        assert_eq!(
            cfg.agents["opencode"].mcp_inject,
            McpInjectMode::OpenCodeEnv
        );
        assert_eq!(
            cfg.agents["claude"].acp_command.as_deref(),
            Some("claude-agent-acp")
        );
        assert_eq!(cfg.agents["claude"].mcp_inject, McpInjectMode::ClaudeConfig);
        assert_eq!(
            cfg.agents["codex"].acp_command.as_deref(),
            Some("codex-acp")
        );
        assert_eq!(cfg.agents["codex"].mcp_inject, McpInjectMode::CodexFlag);
        assert_eq!(
            cfg.agents["antigravity"].acp_command.as_deref(),
            Some("agy")
        );
        assert_eq!(cfg.agents["antigravity"].acp_args, vec!["acp"]);
        assert_eq!(
            cfg.agents["antigravity"].mcp_inject,
            McpInjectMode::AntigravityConfig
        );
    }
    #[test]
    fn instance_file_is_written_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("instance.json");
        let info = InstanceInfo {
            pid: 123,
            url: None,
            port: None,
            cwd: "/tmp".into(),
            version: "test".into(),
            started_at: "now".into(),
            operator_token: Some("secret".into()),
        };
        info.write_to(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "instance.json must not be world-readable");
        }
    }
}

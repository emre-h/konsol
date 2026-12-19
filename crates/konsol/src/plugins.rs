//! Built-in ACP adapter / CLI plugin catalog and async installer.

use std::path::Path;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use crate::app::AppSignal;

#[derive(Debug, Clone)]
pub struct PluginEntry {
    pub id: String,
    pub name: String,
    pub binary: String,
    pub alt_binary: Option<String>,
    pub install_cmd: String,
    pub installed: bool,
    pub installing: bool,
    pub status_note: Option<String>,
}

impl PluginEntry {
    pub fn check_installed(&self) -> bool {
        binary_on_path(&self.binary)
            || self
                .alt_binary
                .as_deref()
                .is_some_and(binary_on_path)
    }
}

pub fn default_plugins() -> Vec<PluginEntry> {
    let mut list = vec![
        PluginEntry {
            id: "opencode-acp".to_string(),
            name: "OpenCode ACP".to_string(),
            binary: "opencode".to_string(),
            alt_binary: None,
            install_cmd: "npm install -g opencode-ai".to_string(),
            installed: false,
            installing: false,
            status_note: None,
        },
        PluginEntry {
            id: "claude-agent-acp".to_string(),
            name: "Claude Code ACP".to_string(),
            binary: "claude-agent-acp".to_string(),
            alt_binary: None,
            install_cmd: "npm install -g @agentclientprotocol/claude-agent-acp".to_string(),
            installed: false,
            installing: false,
            status_note: None,
        },
        PluginEntry {
            id: "codex-acp".to_string(),
            name: "Codex ACP".to_string(),
            binary: "codex-acp".to_string(),
            alt_binary: None,
            install_cmd: "npm install -g @agentclientprotocol/codex-acp".to_string(),
            installed: false,
            installing: false,
            status_note: None,
        },
        PluginEntry {
            id: "antigravity".to_string(),
            name: "Antigravity ACP".to_string(),
            binary: "agy".to_string(),
            alt_binary: Some("antigravity".to_string()),
            install_cmd: String::new(),
            installed: false,
            installing: false,
            status_note: None,
        },
    ];
    for p in &mut list {
        p.installed = p.check_installed();
    }
    list
}

pub fn binary_on_path(program: &str) -> bool {
    let program = program.trim();
    if program.is_empty() {
        return false;
    }
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// Run a plugin's install command in the background (180s timeout) and report
/// the outcome via `AppSignal::PluginInstallFinished`.
pub fn spawn_plugin_install(
    id: String,
    install_cmd: String,
    shell: String,
    signal_tx: UnboundedSender<AppSignal>,
) {
    tokio::spawn(async move {
        let fut = tokio::process::Command::new(&shell)
            .args(["-lc", &install_cmd])
            .stdin(std::process::Stdio::null())
            .output();
        match tokio::time::timeout(Duration::from_secs(180), fut).await {
            Ok(Ok(out)) => {
                if out.status.success() {
                    let _ = signal_tx.send(AppSignal::PluginInstallFinished {
                        id,
                        ok: true,
                        message: "installed".to_string(),
                    });
                } else {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let detail = stderr
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .or_else(|| stdout.lines().rev().find(|l| !l.trim().is_empty()))
                        .unwrap_or("install command failed")
                        .trim()
                        .to_string();
                    let _ = signal_tx.send(AppSignal::PluginInstallFinished {
                        id,
                        ok: false,
                        message: detail,
                    });
                }
            }
            Ok(Err(err)) => {
                let _ = signal_tx.send(AppSignal::PluginInstallFinished {
                    id,
                    ok: false,
                    message: format!("spawn error: {err}"),
                });
            }
            Err(_) => {
                let _ = signal_tx.send(AppSignal::PluginInstallFinished {
                    id,
                    ok: false,
                    message: "timed out after 180s".to_string(),
                });
            }
        }
    });
}

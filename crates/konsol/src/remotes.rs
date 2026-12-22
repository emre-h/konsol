//! Saved Remote (SSH / SFTP) connections shown in the left sidebar and opened
//! as interactive terminal tabs.

use konsol_core::{EffortLevel, RemoteConnection, RemoteKind, RuntimeKind, Tone, expand_tilde};
use serde_json::json;

use crate::app::{App, Launch, Overlay};
use crate::config::McpInjectMode;

/// Build the program and safe argument vector for a saved Remote connection.
pub fn remote_command(remote: &RemoteConnection) -> (String, Vec<String>) {
    let mut args = Vec::new();
    if let Some(identity) = remote
        .identity_file
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        args.push("-i".to_string());
        args.push(identity.to_string());
    }
    match remote.kind {
        RemoteKind::Ssh => {
            if remote.port != 22 {
                args.push("-p".to_string());
                args.push(remote.port.to_string());
            }
            // End option parsing so even a legacy/hand-edited host starting
            // with '-' can never be interpreted as an ssh flag.
            args.push("--".to_string());
            args.push(remote.destination());
            ("ssh".to_string(), args)
        }
        RemoteKind::Sftp => {
            if remote.port != 22 {
                args.push("-P".to_string());
                args.push(remote.port.to_string());
            }
            args.push("--".to_string());
            args.push(remote.destination());
            ("sftp".to_string(), args)
        }
    }
}

/// Validate Remote editor fields. Returns the offending field index (1=Name,
/// 2=Host, 3=User, 4=Port) and message so both Enter and mouse Save keep the
/// modal open with the same error and focus.
pub struct ValidatedRemoteFields {
    pub name: String,
    pub host: String,
    pub user: Option<String>,
    pub port: u16,
    pub identity_file: Option<String>,
}

pub fn validate_remote_fields(
    name: &str,
    host: &str,
    user: &str,
    port: &str,
    identity_file: &str,
) -> Result<ValidatedRemoteFields, (usize, String)> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err((1, "Name must not be empty".to_string()));
    }
    if name.chars().count() > 60 {
        return Err((1, "Name is too long (max 60 chars)".to_string()));
    }
    let host = host.trim().to_string();
    if host.is_empty() {
        return Err((2, "Host must not be empty".to_string()));
    }
    if host.chars().any(char::is_whitespace) || host.starts_with('-') || host.contains('@') {
        return Err((
            2,
            "Host must not contain spaces or '@', and must not start with '-'".to_string(),
        ));
    }
    let user = user.trim().to_string();
    if !user.is_empty()
        && (user.chars().any(char::is_whitespace) || user.starts_with('-') || user.contains('@'))
    {
        return Err((
            3,
            "User must not contain spaces or '@', and must not start with '-'".to_string(),
        ));
    }
    let port_num: u16 = if port.trim().is_empty() {
        22
    } else {
        port.trim()
            .parse::<u16>()
            .map_err(|_| (4, "Port must be a number between 1 and 65535".to_string()))?
    };
    if port_num == 0 {
        return Err((4, "Port must be between 1 and 65535".to_string()));
    }
    let user = if user.is_empty() { None } else { Some(user) };
    let identity = identity_file.trim();
    let identity_file = if identity.is_empty() {
        None
    } else {
        if identity.chars().any(char::is_control) {
            return Err((5, "Identity file contains invalid characters".to_string()));
        }
        Some(expand_tilde(identity).to_string_lossy().into_owned())
    };
    Ok(ValidatedRemoteFields {
        name,
        host,
        user,
        port: port_num,
        identity_file,
    })
}

impl App {
    /// Open the Add/Edit overlay for a saved SSH or SFTP connection.
    pub fn open_remote_editor(&mut self, kind: RemoteKind, editing_id: Option<&str>) {
        let existing = editing_id.and_then(|id| self.remotes.iter().find(|r| r.id == id).cloned());
        let (editing_id, kind, name, host, user, port, identity_file) =
            if let Some(remote) = existing {
                (
                    Some(remote.id),
                    remote.kind,
                    remote.name,
                    remote.host,
                    remote.user.unwrap_or_default(),
                    remote.port.to_string(),
                    remote.identity_file.unwrap_or_default(),
                )
            } else {
                (
                    None,
                    kind,
                    String::new(),
                    String::new(),
                    String::new(),
                    "22".to_string(),
                    String::new(),
                )
            };
        let name_cursor = name.chars().count();
        let host_cursor = host.chars().count();
        let user_cursor = user.chars().count();
        let port_cursor = port.chars().count();
        let identity_file_cursor = identity_file.chars().count();
        self.overlay = Some(Overlay::RemoteEditor {
            editing_id,
            kind,
            name,
            name_cursor,
            host,
            host_cursor,
            user,
            user_cursor,
            port,
            port_cursor,
            identity_file,
            identity_file_cursor,
            active_field: 1,
            error: None,
        });
    }

    /// Validate and persist a saved Remote connection (add or update).
    #[allow(clippy::too_many_arguments)]
    pub fn save_remote(
        &mut self,
        editing_id: Option<String>,
        kind: RemoteKind,
        name: String,
        host: String,
        user: String,
        port: String,
        identity_file: String,
    ) -> Result<(), String> {
        let fields = validate_remote_fields(&name, &host, &user, &port, &identity_file)
            .map_err(|(_, msg)| msg)?;
        let id = editing_id.unwrap_or_else(|| self.next_id("remote"));
        let remote = RemoteConnection {
            id: id.clone(),
            name: fields.name,
            kind,
            host: fields.host,
            port: fields.port,
            user: fields.user,
            identity_file: fields.identity_file,
        };
        if let Some(pos) = self.remotes.iter().position(|r| r.id == id) {
            self.remotes[pos] = remote.clone();
        } else {
            self.remotes.push(remote.clone());
        }
        if let Some(store) = &self.store {
            let _ = store.save_remote(&remote);
        }
        self.persist_state_now(
            Some("remote_saved"),
            Some(json!({
                "id": remote.id,
                "name": remote.name,
                "kind": remote.kind.as_str(),
                "host": remote.host,
                "port": remote.port,
            })),
        );
        self.toast(
            format!("Saved {} connection '{}'", remote.kind.label(), remote.name),
            Tone::Success,
        );
        self.needs_draw = true;
        Ok(())
    }

    /// Ask for confirmation before deleting a saved Remote connection.
    pub fn request_delete_remote(&mut self, remote_id: &str) {
        let Some(remote) = self.remotes.iter().find(|r| r.id == remote_id) else {
            return;
        };
        self.overlay = Some(Overlay::ConfirmDeleteRemote {
            remote_id: remote.id.clone(),
            name: remote.name.clone(),
            selected: 1,
        });
    }

    /// Remove a saved Remote connection (filesystem is untouched).
    pub fn remove_remote(&mut self, remote_id: &str) {
        let Some(pos) = self.remotes.iter().position(|r| r.id == remote_id) else {
            return;
        };
        let removed = self.remotes.remove(pos);
        if let Some(store) = &self.store {
            let _ = store.delete_remote(remote_id);
        }
        self.persist_state_now(
            Some("remote_removed"),
            Some(json!({"id": removed.id, "name": removed.name})),
        );
        self.toast(
            format!(
                "Removed {} connection '{}'",
                removed.kind.label(),
                removed.name
            ),
            Tone::Info,
        );
        self.needs_draw = true;
    }

    /// Open an interactive ssh/sftp terminal tab for a saved Remote connection.
    pub fn open_remote_shell(&mut self, remote_id: &str) {
        let Some(remote) = self.remotes.iter().find(|r| r.id == remote_id).cloned() else {
            self.toast("Remote connection not found", Tone::Warning);
            return;
        };
        let (program, args) = remote_command(&remote);
        if !self.program_available(&program) {
            self.toast(
                format!("'{program}' is not installed or not on PATH"),
                Tone::Danger,
            );
            return;
        }
        let workspace = self.active_workspace_dir();
        let cwd = if workspace.is_dir() {
            workspace
        } else {
            self.cwd.clone()
        };
        let launch = Launch {
            program: program.clone(),
            args,
            label: program.clone(),
            agent: None,
            title: remote.name.clone(),
            startup_delay_ms: 0,
            cwd,
            runtime: RuntimeKind::Pty,
            acp_command: None,
            acp_args: Vec::new(),
            mcp_inject: McpInjectMode::None,
            ready_pattern: None,
            resume_session_id: None,
            model: None,
            effort: EffortLevel::Default,
            role_label: None,
            remote: true,
            permission_policy: None,
            family: None,
            env: Vec::new(),
            setup: None,
        };
        match self.create_tab(launch, true, None) {
            Ok(_) => {
                let msg = format!(
                    "Opened {} connection '{}' ({})",
                    remote.kind.label(),
                    remote.name,
                    remote.destination()
                );
                self.log_activity("remote", msg.clone(), Tone::Info, None, None);
                self.toast(msg, Tone::Success);
            }
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }
}

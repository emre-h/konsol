//! Durable JSONL event log + atomic state snapshot persistence.
//!
//! Stores tasks (including ACP `session_id`s for `session/load` resume),
//! worktrees, mailbox messages, activity events, permission history and ID
//! counters under `<state_dir>/state.json` and `<state_dir>/events.jsonl`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use konsol_core::{
    ActivityEvent, AgentMessage, CustomDialog, Orchestration, PermissionRequestRecord,
    PermissionStatus, Project, RemoteConnection, Task, TaskStatus, ToolbarButton, WorktreeRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Note of tasks that were open when Konsol ended.
pub(crate) const SESSION_ENDED: &str = "previous konsol session ended";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedState {
    pub version: u32,
    pub saved_at: String,
    #[serde(default)]
    pub counters: HashMap<String, u64>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub worktrees: Vec<WorktreeRecord>,
    #[serde(default)]
    pub messages: Vec<AgentMessage>,
    #[serde(default)]
    pub activity: Vec<ActivityEvent>,
    #[serde(default)]
    pub permissions: Vec<PermissionRequestRecord>,
    #[serde(default)]
    pub orchestrations: Vec<Orchestration>,
    #[serde(default)]
    pub projects: Vec<Project>,
    #[serde(default)]
    pub global_toolbar: Vec<ToolbarButton>,
    #[serde(default)]
    pub remotes: Vec<RemoteConnection>,
    #[serde(default)]
    pub custom_dialogs: Vec<CustomDialog>,
    #[serde(default)]
    pub open_tabs: Vec<crate::extras::SavedTab>,
}

impl PersistedState {
    pub const CURRENT_VERSION: u32 = 1;
}

/// Generate an unguessable token for MCP callers. Falls back to a time+pid hash if /dev/urandom is
/// unavailable.
pub(crate) fn random_token() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 24];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h: u64 = 0xcbf29ce484222325 ^ nanos as u64;
    for b in format!("operator:{nanos}:{}", std::process::id()).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}{:016x}", nanos as u64 ^ 0x9e3779b97f4a7c15)
}

/// Open for writing so that only the user can read the file.
fn private_file(path: &Path, append: bool) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    // An older version may have created it readable for everyone.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(file)
}

/// File-backed store living inside Konsol's state directory, plus universal
/// per-orchestration files under `~/.konsol/orchestrations/` (or a custom
/// directory in tests).
#[derive(Debug, Clone)]
pub struct StateStore {
    snapshot_path: PathBuf,
    events_path: PathBuf,
    orchestrations_dir: PathBuf,
    projects_dir: PathBuf,
    remotes_dir: PathBuf,
    global_toolbar_path: PathBuf,
}

impl StateStore {
    #[allow(dead_code)]
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            snapshot_path: dir.join("state.json"),
            events_path: dir.join("events.jsonl"),
            orchestrations_dir: dir.join("orchestrations"),
            projects_dir: dir.join("projects"),
            remotes_dir: dir.join("remotes"),
            global_toolbar_path: dir.join("toolbar.json"),
        }
    }

    pub fn with_orchestrations_dir(state_dir: &Path, orchestrations_dir: &Path) -> Self {
        let base = orchestrations_dir
            .parent()
            .unwrap_or(orchestrations_dir)
            .to_path_buf();
        Self {
            snapshot_path: state_dir.join("state.json"),
            events_path: state_dir.join("events.jsonl"),
            orchestrations_dir: orchestrations_dir.to_path_buf(),
            projects_dir: base.join("projects"),
            remotes_dir: base.join("remotes"),
            global_toolbar_path: base.join("toolbar.json"),
        }
    }

    pub fn snapshot_path(&self) -> &Path {
        &self.snapshot_path
    }

    pub fn orchestrations_dir(&self) -> &Path {
        &self.orchestrations_dir
    }

    #[allow(dead_code)]
    pub fn events_path(&self) -> &Path {
        &self.events_path
    }

    fn orchestration_file(&self, orch_id: &str) -> PathBuf {
        let safe: String = orch_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.orchestrations_dir.join(format!("{safe}.json"))
    }

    /// Atomically save a single orchestration definition to
    /// `<orchestrations_dir>/<id>.json` (default `~/.konsol/orchestrations/`).
    pub fn save_orchestration(&self, orch: &Orchestration) -> Result<()> {
        fs::create_dir_all(&self.orchestrations_dir).with_context(|| {
            format!(
                "cannot create orchestrations dir {}",
                self.orchestrations_dir.display()
            )
        })?;
        let path = self.orchestration_file(&orch.id);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(orch)?;
        fs::write(&tmp, bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("failed to commit {}", path.display()))?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn delete_orchestration(&self, orch_id: &str) -> Result<()> {
        let path = self.orchestration_file(orch_id);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Load all saved orchestrations from `<orchestrations_dir>/*.json`.
    pub fn load_orchestrations(&self) -> Result<Vec<Orchestration>> {
        if !self.orchestrations_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.orchestrations_dir).with_context(|| {
            format!(
                "cannot read orchestrations dir {}",
                self.orchestrations_dir.display()
            )
        })? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            match serde_json::from_str::<Orchestration>(&text) {
                Ok(mut orch) => {
                    for a in &mut orch.agents {
                        a.tab_id = None;
                    }
                    out.push(orch);
                }
                Err(err) => {
                    tracing::warn!(
                        "ignoring invalid orchestration file {}: {err}",
                        path.display()
                    );
                }
            }
        }
        out.sort_by(|a, b| {
            a.created_epoch_secs
                .cmp(&b.created_epoch_secs)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    fn project_file(&self, project_id: &str) -> PathBuf {
        let safe: String = project_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.projects_dir.join(format!("{safe}.json"))
    }

    /// Atomically save a single project record to `<projects_dir>/<id>.json`.
    pub fn save_project(&self, project: &Project) -> Result<()> {
        fs::create_dir_all(&self.projects_dir).with_context(|| {
            format!("cannot create projects dir {}", self.projects_dir.display())
        })?;
        let path = self.project_file(&project.id);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(project)?;
        fs::write(&tmp, bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("failed to commit {}", path.display()))?;
        Ok(())
    }

    pub fn delete_project(&self, project_id: &str) -> Result<()> {
        let path = self.project_file(project_id);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Load all saved projects from `<projects_dir>/*.json`.
    pub fn load_projects(&self) -> Result<Vec<Project>> {
        if !self.projects_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.projects_dir)
            .with_context(|| format!("cannot read projects dir {}", self.projects_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            match serde_json::from_str::<Project>(&text) {
                Ok(proj) => out.push(proj),
                Err(err) => {
                    tracing::warn!("ignoring invalid project file {}: {err}", path.display());
                }
            }
        }
        out.sort_by(|a, b| {
            b.last_opened_epoch_secs
                .cmp(&a.last_opened_epoch_secs)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(out)
    }

    fn remote_file(&self, remote_id: &str) -> PathBuf {
        let safe: String = remote_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.remotes_dir.join(format!("{safe}.json"))
    }

    /// Atomically save a single Remote connection to `<remotes_dir>/<id>.json`.
    pub fn save_remote(&self, remote: &RemoteConnection) -> Result<()> {
        fs::create_dir_all(&self.remotes_dir)
            .with_context(|| format!("cannot create remotes dir {}", self.remotes_dir.display()))?;
        let path = self.remote_file(&remote.id);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(remote)?;
        fs::write(&tmp, bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("failed to commit {}", path.display()))?;
        Ok(())
    }

    pub fn delete_remote(&self, remote_id: &str) -> Result<()> {
        let path = self.remote_file(remote_id);
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Load all saved Remote connections from `<remotes_dir>/*.json`.
    pub fn load_remotes(&self) -> Result<Vec<RemoteConnection>> {
        if !self.remotes_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.remotes_dir)
            .with_context(|| format!("cannot read remotes dir {}", self.remotes_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            match serde_json::from_str::<RemoteConnection>(&text) {
                Ok(remote) => out.push(remote),
                Err(err) => {
                    tracing::warn!("ignoring invalid remote file {}: {err}", path.display());
                }
            }
        }
        out.sort_by(|a, b| {
            let an =
                a.id.strip_prefix("remote-")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(u64::MAX);
            let bn =
                b.id.strip_prefix("remote-")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(u64::MAX);
            an.cmp(&bn).then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    /// Atomically save the universal Action Ribbon buttons to `<konsol_home>/toolbar.json`.
    pub fn save_global_toolbar(&self, buttons: &[ToolbarButton]) -> Result<()> {
        if let Some(parent) = self.global_toolbar_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.global_toolbar_path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(buttons)?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &self.global_toolbar_path)?;
        Ok(())
    }

    /// Load the universal Action Ribbon file. Returns `Ok(None)` when the file
    /// does not exist (legacy state.json fallback), and `Ok(Some(vec![]))` when
    /// the file exists but is explicitly empty (the user removed every button).
    pub fn load_global_toolbar(&self) -> Result<Option<Vec<ToolbarButton>>> {
        if !self.global_toolbar_path.exists() {
            return Ok(None);
        }
        let text = fs::read_to_string(&self.global_toolbar_path)?;
        let buttons = serde_json::from_str::<Vec<ToolbarButton>>(&text).unwrap_or_default();
        Ok(Some(buttons))
    }

    /// Atomically write the latest workspace snapshot (`state.json.tmp` -> `state.json`)
    /// and mirror every orchestration into `<orchestrations_dir>/<id>.json`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn save_snapshot(&self, state: &PersistedState) -> Result<()> {
        for orch in &state.orchestrations {
            self.save_orchestration(orch)?;
        }
        self.save_snapshot_only(state)
    }

    /// Atomically write only `state.json` without re-writing per-orchestration JSON files.
    pub fn save_snapshot_only(&self, state: &PersistedState) -> Result<()> {
        if let Some(parent) = self.snapshot_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create state dir {}", parent.display()))?;
        }
        let tmp = self.snapshot_path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(state)?;
        private_file(&tmp, false)
            .and_then(|mut file| file.write_all(&bytes))
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &self.snapshot_path)
            .with_context(|| format!("failed to commit {}", self.snapshot_path.display()))?;
        Ok(())
    }

    /// Append a single structured JSONL event to `events.jsonl`.
    pub fn append_event(&self, kind: &str, payload: Value) -> Result<()> {
        if let Some(parent) = self.events_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let record = json!({
            "at": chrono::Local::now().to_rfc3339(),
            "kind": kind,
            "data": payload,
        });
        let mut line = serde_json::to_string(&record)?;
        line.push('\n');
        let mut file = private_file(&self.events_path, true)?;
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Keep an unreadable snapshot; the next save would replace it.
    pub fn set_aside_snapshot(&self) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let to = self
            .snapshot_path
            .with_extension(format!("json.unreadable-{stamp}"));
        if fs::rename(&self.snapshot_path, &to).is_ok() {
            tracing::warn!("kept the unreadable state as {}", to.display());
        }
    }

    /// Load the last persisted snapshot and universal orchestrations from
    /// `<orchestrations_dir>/*.json`. Any previously running non-terminal tasks
    /// are reconciled (tabs cleared; running ones marked cancelled while
    /// preserving `acp_session_id` for resume; pending permissions marked
    /// cancelled).
    pub fn load_snapshot(&self) -> Result<Option<PersistedState>> {
        let dir_orchs = self.load_orchestrations().unwrap_or_default();
        let dir_projects = self.load_projects().unwrap_or_default();
        let dir_remotes = self.load_remotes().unwrap_or_default();
        let dir_global_tb = self.load_global_toolbar().unwrap_or(None);
        let has_dir_global_tb = dir_global_tb.is_some();
        let mut state = if self.snapshot_path.exists() {
            let text = fs::read_to_string(&self.snapshot_path)
                .with_context(|| format!("cannot read {}", self.snapshot_path.display()))?;
            serde_json::from_str::<PersistedState>(&text).with_context(|| {
                format!("invalid state snapshot {}", self.snapshot_path.display())
            })?
        } else if !dir_orchs.is_empty()
            || !dir_projects.is_empty()
            || !dir_remotes.is_empty()
            || has_dir_global_tb
        {
            PersistedState {
                version: PersistedState::CURRENT_VERSION,
                saved_at: String::new(),
                counters: HashMap::new(),
                tasks: Vec::new(),
                worktrees: Vec::new(),
                messages: Vec::new(),
                activity: Vec::new(),
                permissions: Vec::new(),
                orchestrations: Vec::new(),
                projects: Vec::new(),
                global_toolbar: Vec::new(),
                remotes: Vec::new(),
                custom_dialogs: Vec::new(),
                open_tabs: Vec::new(),
            }
        } else {
            return Ok(None);
        };

        for task in &mut state.tasks {
            task.tab_id = None;
            task.terminal_id = None;
            task.verifying = false;
            task.wake_notices.clear();
            // Queued tasks waited on a dependency or a free slot of the session
            // that just ended; never auto-launch agents on the next startup.
            if !task.status.is_terminal() {
                task.status = TaskStatus::Cancelled;
                task.pending_spec = None;
                if task.note.is_none() {
                    task.note = Some(SESSION_ENDED.to_string());
                }
            }
        }
        for perm in &mut state.permissions {
            if perm.status == PermissionStatus::Pending {
                perm.status = PermissionStatus::Cancelled;
            }
        }

        // Merge universal ~/.konsol/orchestrations/*.json with any legacy
        // orchestrations stored in state.json (per-file wins on id match).
        let mut merged: Vec<Orchestration> = dir_orchs;
        for mut legacy in std::mem::take(&mut state.orchestrations) {
            for a in &mut legacy.agents {
                a.tab_id = None;
            }
            if !merged.iter().any(|o| o.id == legacy.id) {
                merged.push(legacy);
            }
        }
        merged.sort_by(|a, b| {
            a.created_epoch_secs
                .cmp(&b.created_epoch_secs)
                .then_with(|| a.id.cmp(&b.id))
        });

        // Advance ID counters past every loaded orchestration & member agent so
        // creating new ones from any directory never collides with saved files.
        for orch in &merged {
            if let Some(n) = orch
                .id
                .strip_prefix("orch-")
                .and_then(|s| s.parse::<u64>().ok())
            {
                let entry = state.counters.entry("orch".to_string()).or_insert(0);
                if n > *entry {
                    *entry = n;
                }
            }
            for a in &orch.agents {
                if let Some(n) = a.id.strip_prefix("oa-").and_then(|s| s.parse::<u64>().ok()) {
                    let entry = state.counters.entry("oa".to_string()).or_insert(0);
                    if n > *entry {
                        *entry = n;
                    }
                }
            }
        }
        state.orchestrations = merged;

        // Merge projects from universal ~/.konsol/projects/*.json
        let mut merged_projects = dir_projects;
        for legacy in std::mem::take(&mut state.projects) {
            if !merged_projects.iter().any(|p| p.id == legacy.id) {
                merged_projects.push(legacy);
            }
        }
        merged_projects.sort_by(|a, b| {
            b.last_opened_epoch_secs
                .cmp(&a.last_opened_epoch_secs)
                .then_with(|| a.name.cmp(&b.name))
        });
        for proj in &merged_projects {
            if let Some(n) = proj
                .id
                .strip_prefix("proj-")
                .and_then(|s| s.parse::<u64>().ok())
            {
                let entry = state.counters.entry("proj".to_string()).or_insert(0);
                if n > *entry {
                    *entry = n;
                }
            }
        }
        state.projects = merged_projects;

        // Trust universal ~/.konsol/remotes/*.json once the directory exists;
        // only fall back to legacy snapshot entries when it was never created.
        let remotes_dir_exists = self.remotes_dir.exists();
        let mut merged_remotes = dir_remotes;
        if !remotes_dir_exists {
            for legacy in std::mem::take(&mut state.remotes) {
                if !merged_remotes.iter().any(|r| r.id == legacy.id) {
                    merged_remotes.push(legacy);
                }
            }
        }
        merged_remotes.sort_by(|a, b| {
            let an =
                a.id.strip_prefix("remote-")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(u64::MAX);
            let bn =
                b.id.strip_prefix("remote-")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(u64::MAX);
            an.cmp(&bn).then_with(|| a.id.cmp(&b.id))
        });
        for remote in &merged_remotes {
            if let Some(n) = remote
                .id
                .strip_prefix("remote-")
                .and_then(|s| s.parse::<u64>().ok())
            {
                let entry = state.counters.entry("remote".to_string()).or_insert(0);
                if n > *entry {
                    *entry = n;
                }
            }
        }
        state.remotes = merged_remotes;
        if let Some(buttons) = dir_global_tb {
            state.global_toolbar = buttons;
        }
        Ok(Some(state))
    }

    /// Remove persisted snapshot and event log.
    pub fn clear(&self) -> Result<()> {
        if self.snapshot_path.exists() {
            fs::remove_file(&self.snapshot_path)?;
        }
        if self.events_path.exists() {
            fs::remove_file(&self.events_path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use konsol_core::{PermissionPolicy, RuntimeKind};

    #[test]
    fn snapshot_and_event_log_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(tmp.path());
        let mut counters = HashMap::new();
        counters.insert("task".into(), 3);
        let state = PersistedState {
            open_tabs: Vec::new(),
            version: PersistedState::CURRENT_VERSION,
            saved_at: "2026-12-19T10:00:00Z".into(),
            counters,
            tasks: vec![Task {
                id: "task-1".into(),
                title: "API".into(),
                prompt: Some("build".into()),
                agent: Some("opencode".into()),
                command: None,
                status: TaskStatus::Working,
                tab_id: Some("tab-2".into()),
                terminal_id: Some("term-2".into()),
                cwd: "/tmp".into(),
                repo: None,
                worktree: None,
                note: None,
                exit_code: None,
                parent_id: None,
                queue: Vec::new(),
                parent_notified: false,
                parent_needs_input_notified: false,
                wake_notices: Vec::new(),
                role: None,
                scope: None,
                depends_on: Vec::new(),
                verify_cmd: None,
                max_verify_retries: 2,
                permission_policy: PermissionPolicy::AutoInWorktree,
                runtime: RuntimeKind::Acp,
                acp_session_id: Some("sess-99".into()),
                completion: None,
                verification: None,
                verifying: false,
                verify_epoch: 0,
                pending_spec: None,
                model: None,
                effort: konsol_core::EffortLevel::Default,
                orchestration_id: None,
                created_at: "10:00:00".into(),
                updated_at: "10:00:00".into(),
            }],
            worktrees: Vec::new(),
            messages: Vec::new(),
            activity: Vec::new(),
            permissions: Vec::new(),
            orchestrations: Vec::new(),
            projects: Vec::new(),
            global_toolbar: Vec::new(),
            remotes: Vec::new(),
            custom_dialogs: Vec::new(),
        };
        store.save_snapshot(&state).unwrap();
        store
            .append_event("task_created", json!({"task_id": "task-1"}))
            .unwrap();

        let loaded = store.load_snapshot().unwrap().unwrap();
        assert_eq!(loaded.counters.get("task"), Some(&3));
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(loaded.tasks[0].status, TaskStatus::Cancelled);
        assert_eq!(loaded.tasks[0].acp_session_id.as_deref(), Some("sess-99"));
        assert!(loaded.tasks[0].tab_id.is_none());

        let log = fs::read_to_string(store.events_path()).unwrap();
        assert!(log.contains("task_created"));

        store.clear().unwrap();
        assert!(store.load_snapshot().unwrap().is_none());
    }

    #[test]
    fn orchestration_files_persist_and_advance_counters_without_state_json() {
        use konsol_core::{AgentAssignment, EffortLevel, OrchestrationAgent};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let orchs_dir = tmp.path().join("konsol-home").join("orchestrations");
        let store = StateStore::with_orchestrations_dir(&state_dir, &orchs_dir);

        let orch = Orchestration {
            id: "orch-3".into(),
            name: "Spacecraft".into(),
            goal: Some("Launch telemetry".into()),
            run_number: 1,
            backlog: Vec::new(),
            run_history: Vec::new(),
            cwd: "/tmp/spacecraft".into(),
            created_at: "10:00:00".into(),
            created_epoch_secs: 1_700_000_000,
            mode: konsol_core::OrchestrationMode::Parallel,
            agents: vec![OrchestrationAgent {
                id: "oa-5".into(),
                agent: "opencode".into(),
                assignment: AgentAssignment::Implementation,
                model: Some("anthropic/claude-sonnet-4-6".into()),
                effort: EffortLevel::High,
                worktree: false,
                runtime: RuntimeKind::Pty,
                color: konsol_core::AgentColor::Auto,
                task_id: None,
                tab_id: Some("tab-9".into()),
                added_at: "10:00:01".into(),
            }],
        };
        store.save_orchestration(&orch).unwrap();
        assert!(orchs_dir.join("orch-3.json").is_file());

        // Even with no state.json, load_snapshot restores universal orchestrations,
        // clears stale tab_ids, and advances counters past orch-3 and oa-5.
        let loaded = store.load_snapshot().unwrap().unwrap();
        assert_eq!(loaded.orchestrations.len(), 1);
        assert_eq!(loaded.orchestrations[0].cwd, "/tmp/spacecraft");
        assert!(loaded.orchestrations[0].agents[0].tab_id.is_none());
        assert_eq!(loaded.counters.get("orch"), Some(&3));
        assert_eq!(loaded.counters.get("oa"), Some(&5));
    }
    #[test]
    fn explicitly_empty_toolbar_file_overrides_stale_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(tmp.path());
        let button: ToolbarButton = serde_json::from_value(json!({
            "id": "stale",
            "label": "Stale",
            "icon": [">_"],
            "action": {"kind": "notify", "message": "old"}
        }))
        .unwrap();
        let state = PersistedState {
            open_tabs: Vec::new(),
            version: PersistedState::CURRENT_VERSION,
            saved_at: String::new(),
            counters: HashMap::new(),
            tasks: Vec::new(),
            worktrees: Vec::new(),
            messages: Vec::new(),
            activity: Vec::new(),
            permissions: Vec::new(),
            orchestrations: Vec::new(),
            projects: Vec::new(),
            global_toolbar: vec![button],
            remotes: Vec::new(),
            custom_dialogs: Vec::new(),
        };
        store.save_snapshot_only(&state).unwrap();
        // User removed every global button: toolbar.json exists and is empty [].
        store.save_global_toolbar(&[]).unwrap();
        let loaded = store.load_snapshot().unwrap().unwrap();
        assert!(
            loaded.global_toolbar.is_empty(),
            "explicitly empty toolbar.json must override stale state.json buttons"
        );
    }
    #[test]
    fn deleted_remote_does_not_resurrect_from_legacy_snapshot_once_dir_exists() {
        use konsol_core::{RemoteConnection, RemoteKind};

        let tmp = tempfile::tempdir().unwrap();
        let store = StateStore::in_dir(tmp.path());
        let remote = RemoteConnection {
            id: "remote-7".into(),
            name: "prod".into(),
            kind: RemoteKind::Ssh,
            host: "example.com".into(),
            port: 22,
            user: None,
            identity_file: None,
        };
        let state = PersistedState {
            open_tabs: Vec::new(),
            version: PersistedState::CURRENT_VERSION,
            saved_at: "now".into(),
            counters: HashMap::new(),
            tasks: Vec::new(),
            worktrees: Vec::new(),
            messages: Vec::new(),
            activity: Vec::new(),
            permissions: Vec::new(),
            orchestrations: Vec::new(),
            projects: Vec::new(),
            global_toolbar: Vec::new(),
            remotes: vec![remote.clone()],
            custom_dialogs: Vec::new(),
        };
        store.save_snapshot(&state).unwrap();
        // No remotes dir yet -> legacy snapshot fallback still loads it.
        assert_eq!(store.load_snapshot().unwrap().unwrap().remotes.len(), 1);
        // Once remotes dir exists, authoritative per-file store wins even if
        // the snapshot still has a stale entry.
        std::fs::create_dir_all(tmp.path().join("remotes")).unwrap();
        assert!(store.load_snapshot().unwrap().unwrap().remotes.is_empty());
    }
}

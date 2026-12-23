//! Agent Client Protocol (ACP) v1 client over newline-delimited JSON-RPC 2.0 stdio.
//!
//! ACP is the control plane from Konsol down to coding agents (`opencode acp`,
//! `claude-agent-acp`, `codex-acp`, or any ACP-compatible adapter):
//! - `initialize` negotiates protocol version and client capabilities.
//! - `session/new` (or `session/load`) binds the workspace `cwd` and automatically
//!   injects Konsol's per-task MCP server (`mcpServers`).
//! - `session/prompt` sends prompts deterministically (no `startup_delay_ms`) and
//!   returns an explicit `stopReason`.
//! - `session/update` notifications stream thoughts, messages, tool calls and plans.
//! - `session/request_permission` routes approval requests back to Konsol's policy
//!   engine and sidebar UI.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use konsol_core::{EffortLevel, PermissionOption, PermissionPolicy, TaskScope};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Notify, mpsc::UnboundedSender, oneshot};

/// MCP server definition injected into ACP `session/new` / `session/load`.
#[derive(Debug, Clone)]
pub enum AcpMcpServer {
    Http {
        name: String,
        url: String,
        headers: Vec<(String, String)>,
    },
    Stdio {
        name: String,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
}

impl AcpMcpServer {
    pub fn to_acp_json(&self) -> Value {
        match self {
            Self::Http { name, url, headers } => {
                let hdrs: Vec<Value> = headers
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "type": "http",
                    "name": name,
                    "url": url,
                    "headers": hdrs,
                })
            }
            Self::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let env_list: Vec<Value> = env
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "name": name,
                    "command": command,
                    "args": args,
                    "env": env_list,
                })
            }
        }
    }
}

/// Specification for spawning an ACP agent subprocess.
#[derive(Debug, Clone)]
pub struct AcpSpawnRequest {
    /// Logical identifier (usually the tab/slot id) attached to every event.
    pub tag: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub mcp_servers: Vec<AcpMcpServer>,
    /// Optional previous ACP session id to resume via `session/load`.
    pub resume_session_id: Option<String>,
    pub client_version: String,
    /// Effective task permission policy used to gate legacy `fs/write_text_file`.
    pub permission_policy: PermissionPolicy,
    /// Optional task file scope (readonly/writable patterns).
    pub scope: Option<TaskScope>,
    /// Model and reasoning effort to select once the session is open.
    pub model: Option<String>,
    pub effort: EffortLevel,
}

const CONFIG_OPTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

struct ConfigChoice {
    config_id: String,
    value: String,
    current: bool,
}

/// First of `choices` that a config option of `category` offers. Values may be
/// listed directly or inside groups.
fn find_config_choice(options: &Value, category: &str, choices: &[&str]) -> Option<ConfigChoice> {
    let option = options.as_array()?.iter().find(|o| {
        let is = |key: &str| o.get(key).and_then(Value::as_str) == Some(category);
        is("category") || is("id")
    })?;
    let config_id = option.get("id")?.as_str()?;
    let values: Vec<&Value> = option
        .get("options")?
        .as_array()?
        .iter()
        .flat_map(
            |entry| match entry.get("options").and_then(Value::as_array) {
                Some(group) => group.iter().collect(),
                None => vec![entry],
            },
        )
        .collect();
    let value = choices.iter().find_map(|choice| {
        let matches = |key: &str| {
            values.iter().find(|v| {
                v.get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case(choice))
            })
        };
        matches("value")
            .or_else(|| matches("name"))?
            .get("value")?
            .as_str()
    })?;
    Some(ConfigChoice {
        config_id: config_id.to_string(),
        value: value.to_string(),
        current: option.get("currentValue").and_then(Value::as_str) == Some(value),
    })
}

/// Reply sent back to an ACP agent's `session/request_permission` call.
#[derive(Debug, Clone)]
pub enum AcpPermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

impl AcpPermissionOutcome {
    pub fn to_acp_json(&self) -> Value {
        match self {
            Self::Selected { option_id } => json!({
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id,
                }
            }),
            Self::Cancelled => json!({
                "outcome": {
                    "outcome": "cancelled",
                }
            }),
        }
    }
}

/// Structured events emitted by an [`AcpHandle`] to the application loop.
#[derive(Debug)]
pub enum AcpEvent {
    SessionReady {
        tag: String,
        session_id: String,
        agent_name: Option<String>,
        agent_version: Option<String>,
    },
    SessionFailed {
        tag: String,
        error: String,
    },
    MessageChunk {
        tag: String,
        text: String,
    },
    ThoughtChunk {
        tag: String,
        text: String,
    },
    ToolCall {
        tag: String,
        call_id: String,
        title: String,
        kind: String,
        status: String,
        detail: Option<String>,
        path: Option<String>,
    },
    Plan {
        tag: String,
        entries: Vec<(String, String)>,
    },
    PromptCompleted {
        tag: String,
        stop_reason: String,
    },
    PromptFailed {
        tag: String,
        error: String,
    },
    PermissionRequested {
        tag: String,
        session_id: String,
        tool_name: String,
        title: String,
        detail: Option<String>,
        path: Option<String>,
        kind: String,
        options: Vec<PermissionOption>,
        reply: oneshot::Sender<AcpPermissionOutcome>,
    },
    /// Something the user should know about the session's setup.
    Notice {
        tag: String,
        text: String,
    },
    Stderr {
        tag: String,
        line: String,
    },
    Exited {
        tag: String,
        exit_code: Option<i32>,
        success: bool,
    },
}

struct AcpInner {
    tag: String,
    cwd: PathBuf,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: tokio::sync::Mutex<Option<Child>>,
    child_pid: Option<u32>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
    session_id: Mutex<Option<String>>,
    init_error: Mutex<Option<String>>,
    ready_notify: Notify,
    ready: AtomicBool,
    alive: AtomicBool,
    busy: AtomicBool,
    exit_code: Mutex<Option<i32>>,
    permission_policy: Mutex<PermissionPolicy>,
    scope: Mutex<Option<TaskScope>>,
    /// Serializes `session/prompt` turns so concurrent prompt requests queue
    /// instead of racing on the same ACP session.
    prompt_lock: tokio::sync::Mutex<()>,
    prompts_pending: AtomicUsize,
    /// Prompts whose turn has not started, in the order they will be sent.
    waiting: Mutex<VecDeque<Waiting>>,
    /// The agent accepts pictures in prompts.
    takes_pictures: AtomicBool,
    events: UnboundedSender<AcpEvent>,
}

#[derive(Debug)]
struct Waiting {
    id: u64,
    text: String,
    files: Vec<PathBuf>,
}

/// Larger pictures are only named; agents refuse them.
const MAX_PICTURE: u64 = 10 * 1024 * 1024;

/// A file as part of a prompt: pictures themselves, others as a link.
async fn attachment(path: &Path, pictures: bool) -> Value {
    let ending = path.extension().unwrap_or_default().to_string_lossy();
    let kind = match ending.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    };
    let uri = konsol_core::file_uri(path);
    if let Some(kind) = kind.filter(|_| pictures)
        && let Ok(meta) = tokio::fs::metadata(path).await
        && meta.len() <= MAX_PICTURE
        && let Ok(bytes) = tokio::fs::read(path).await
    {
        let data = konsol_core::base64_encode(&bytes);
        return json!({ "type": "image", "mimeType": kind, "data": data, "uri": uri });
    }
    let name = path.file_name().unwrap_or(path.as_os_str());
    json!({ "type": "resource_link", "uri": uri, "name": name.to_string_lossy() })
}

/// Cloneable handle to a running ACP agent subprocess.
#[derive(Clone)]
pub struct AcpHandle {
    inner: Arc<AcpInner>,
}

impl std::fmt::Debug for AcpHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpHandle")
            .field("tag", &self.inner.tag)
            .field("alive", &self.is_alive())
            .field("busy", &self.is_busy())
            .field("session_id", &self.session_id())
            .finish()
    }
}

impl AcpHandle {
    /// OS process id of the ACP adapter subprocess, when known.
    pub fn pid(&self) -> Option<u32> {
        self.inner.child_pid
    }

    /// Spawn the ACP agent subprocess, start background I/O readers, and run
    /// `initialize` + `session/new` (or `session/load`).
    pub fn spawn(req: AcpSpawnRequest, events: UnboundedSender<AcpEvent>) -> Result<Self> {
        let mut cmd = Command::new(&req.program);
        cmd.args(&req.args)
            .current_dir(&req.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &req.env {
            cmd.env(k, v);
        }
        // Prevent nested Claude/agent session guards from blocking child agents.
        cmd.env_remove("CLAUDECODE");
        // Put the ACP adapter in its own process group so shutdown terminates
        // both the adapter and any subprocesses (e.g. MCP servers) it spawned.
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP agent '{}'", req.program))?;
        let child_pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("ACP subprocess stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("ACP subprocess stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("ACP subprocess stderr unavailable"))?;

        let inner = Arc::new(AcpInner {
            tag: req.tag.clone(),
            cwd: req.cwd.clone(),
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            child: tokio::sync::Mutex::new(Some(child)),
            child_pid,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            session_id: Mutex::new(None),
            init_error: Mutex::new(None),
            ready_notify: Notify::new(),
            ready: AtomicBool::new(false),
            alive: AtomicBool::new(true),
            busy: AtomicBool::new(false),
            exit_code: Mutex::new(None),
            permission_policy: Mutex::new(req.permission_policy),
            scope: Mutex::new(req.scope.clone()),
            prompt_lock: tokio::sync::Mutex::new(()),
            prompts_pending: AtomicUsize::new(0),
            waiting: Mutex::default(),
            takes_pictures: AtomicBool::new(false),
            events,
        });

        let handle = Self {
            inner: Arc::clone(&inner),
        };

        // Stdout JSON-RPC reader task.
        {
            let h = handle.clone();
            tokio::spawn(async move {
                h.read_stdout_loop(stdout).await;
            });
        }

        // Stderr reader task.
        {
            let inner_err = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let _ = inner_err.events.send(AcpEvent::Stderr {
                            tag: inner_err.tag.clone(),
                            line: trimmed.to_string(),
                        });
                    }
                }
            });
        }

        // Handshake task: initialize -> session/load or session/new.
        {
            let h = handle.clone();
            let mcp_servers = req.mcp_servers.clone();
            let resume = req.resume_session_id.clone();
            let client_version = req.client_version.clone();
            let model = req.model.clone();
            let effort = req.effort;
            tokio::spawn(async move {
                if let Err(err) = h
                    .run_handshake(
                        &client_version,
                        &mcp_servers,
                        resume.as_deref(),
                        model.as_deref(),
                        effort,
                    )
                    .await
                {
                    let msg = format!("{err:#}");
                    if let Ok(mut e) = h.inner.init_error.lock() {
                        *e = Some(msg.clone());
                    }
                    h.inner.ready.store(true, Ordering::SeqCst);
                    h.inner.ready_notify.notify_waiters();
                    let _ = h.inner.events.send(AcpEvent::SessionFailed {
                        tag: h.inner.tag.clone(),
                        error: msg,
                    });
                }
            });
        }

        Ok(handle)
    }

    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst)
    }

    pub fn is_busy(&self) -> bool {
        self.inner.busy.load(Ordering::SeqCst)
            || self.inner.prompts_pending.load(Ordering::SeqCst) > 0
    }

    /// Update the effective permission policy / scope used by client-side ACP
    /// filesystem methods (called once the owning task record exists).
    pub fn set_fs_policy(&self, policy: PermissionPolicy, scope: Option<TaskScope>) {
        if let Ok(mut p) = self.inner.permission_policy.lock() {
            *p = policy;
        }
        if let Ok(mut s) = self.inner.scope.lock() {
            *s = scope;
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.inner.exit_code.lock().ok().and_then(|g| *g)
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner.session_id.lock().ok().and_then(|g| g.clone())
    }

    /// Wait until `initialize` + `session/new` has finished and return the session id.
    pub async fn wait_ready(&self) -> Result<String> {
        loop {
            if self.inner.ready.load(Ordering::SeqCst) {
                if let Some(err) = self.inner.init_error.lock().ok().and_then(|g| g.clone()) {
                    return Err(anyhow!(err));
                }
                if let Some(sid) = self.session_id() {
                    return Ok(sid);
                }
                return Err(anyhow!("ACP session ended before becoming ready"));
            }
            if !self.is_alive() {
                return Err(anyhow!("ACP agent exited before session became ready"));
            }
            self.inner.ready_notify.notified().await;
        }
    }

    /// Send a prompt asynchronously; waits for the session handshake automatically
    /// (no arbitrary sleep needed) and emits `PromptCompleted` / `PromptFailed`.
    pub fn send_prompt(&self, text: String) {
        self.send_prompt_with(text, Vec::new());
    }

    /// Like [`Self::send_prompt`], with files that `text` mentions.
    pub fn send_prompt_with(&self, text: String, files: Vec<PathBuf>) {
        let h = self.clone();
        h.inner.prompts_pending.fetch_add(1, Ordering::SeqCst);
        let id = h.inner.next_id.fetch_add(1, Ordering::SeqCst);
        h.waiting().push_back(Waiting { id, text, files });
        tokio::spawn(async move {
            // Only one `session/prompt` may be in flight per ACP session; extra
            // prompts queue behind the current turn. This also prevents two
            // prompts racing during initial handshake.
            let _prompt_guard = h.inner.prompt_lock.lock().await;
            let ready = h.wait_ready().await;
            // The first in line, which need not be the one sent with this
            // call. Nothing is left when a prompt was withdrawn.
            let Some(Waiting { text, files, .. }) = h.waiting().pop_front() else {
                return;
            };
            let sid = match ready {
                Ok(sid) => sid,
                Err(err) => {
                    h.inner.prompts_pending.fetch_sub(1, Ordering::SeqCst);
                    let _ = h.inner.events.send(AcpEvent::PromptFailed {
                        tag: h.inner.tag.clone(),
                        error: format!("{err:#}"),
                    });
                    return;
                }
            };
            h.inner.busy.store(true, Ordering::SeqCst);
            let mut prompt = vec![json!({ "type": "text", "text": text })];
            let pictures = h.inner.takes_pictures.load(Ordering::SeqCst);
            for file in &files {
                prompt.push(attachment(file, pictures).await);
            }
            let params = json!({ "sessionId": sid, "prompt": prompt });
            let result = h.request("session/prompt", params).await;
            h.inner.busy.store(false, Ordering::SeqCst);
            h.inner.prompts_pending.fetch_sub(1, Ordering::SeqCst);
            match result {
                Ok(val) => {
                    let stop_reason = val
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .unwrap_or("end_turn")
                        .to_string();
                    let _ = h.inner.events.send(AcpEvent::PromptCompleted {
                        tag: h.inner.tag.clone(),
                        stop_reason,
                    });
                }
                Err(err) => {
                    let _ = h.inner.events.send(AcpEvent::PromptFailed {
                        tag: h.inner.tag.clone(),
                        error: format!("{err:#}"),
                    });
                }
            }
        });
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, VecDeque<Waiting>> {
        self.inner.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Prompts that wait for the current turn to end.
    pub fn queued(&self) -> Vec<(u64, String)> {
        let waiting = self.waiting();
        waiting.iter().map(|w| (w.id, w.text.clone())).collect()
    }

    /// Do not send a waiting prompt. False when its turn has started.
    pub fn withdraw(&self, id: u64) -> bool {
        let mut waiting = self.waiting();
        let Some(at) = waiting.iter().position(|w| w.id == id) else {
            return false;
        };
        waiting.remove(at);
        self.inner.prompts_pending.fetch_sub(1, Ordering::SeqCst);
        true
    }

    /// Send a waiting prompt before the others. False when its turn has started.
    pub fn prefer(&self, id: u64) -> bool {
        let mut waiting = self.waiting();
        let Some(at) = waiting.iter().position(|w| w.id == id) else {
            return false;
        };
        if let Some(prompt) = waiting.remove(at) {
            waiting.push_front(prompt);
        }
        true
    }

    /// Send `session/cancel` notification for the active turn.
    pub fn cancel(&self) {
        let h = self.clone();
        tokio::spawn(async move {
            if let Some(sid) = h.session_id() {
                let _ = h
                    .notify("session/cancel", json!({ "sessionId": sid }))
                    .await;
            }
        });
    }

    /// Terminate the ACP subprocess asynchronously (fire-and-forget).
    pub fn kill(&self) {
        let h = self.clone();
        tokio::spawn(async move {
            h.shutdown().await;
        });
    }

    /// Terminate the ACP subprocess and its entire process group, awaiting
    /// process exit before returning.
    pub async fn shutdown(&self) {
        {
            let mut stdin_guard = self.inner.stdin.lock().await;
            *stdin_guard = None;
        }
        #[cfg(unix)]
        if let Some(pid) = self.inner.child_pid {
            let pgid = format!("-{pid}");
            let _ = std::process::Command::new("kill")
                .args(["-s", "TERM", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let _ = std::process::Command::new("kill")
                .args(["-s", "KILL", "--", &pgid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let mut child_guard = self.inner.child.lock().await;
        if let Some(child) = child_guard.as_mut() {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(std::time::Duration::from_millis(300), child.wait()).await;
        }
    }

    async fn run_handshake(
        &self,
        client_version: &str,
        mcp_servers: &[AcpMcpServer],
        resume_session_id: Option<&str>,
        model: Option<&str>,
        effort: EffortLevel,
    ) -> Result<()> {
        let init_res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": {
                            "readTextFile": true,
                            "writeTextFile": true
                        },
                        "terminal": false
                    },
                    "clientInfo": {
                        "name": "konsol",
                        "title": "Konsol",
                        "version": client_version
                    }
                }),
            )
            .await
            .context("ACP initialize failed")?;

        let agent_name = init_res
            .pointer("/agentInfo/name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let agent_version = init_res
            .pointer("/agentInfo/version")
            .and_then(Value::as_str)
            .map(str::to_string);
        let pictures = init_res
            .pointer("/agentCapabilities/promptCapabilities/image")
            .and_then(Value::as_bool);
        self.inner
            .takes_pictures
            .store(pictures == Some(true), Ordering::SeqCst);
        let supports_load = init_res
            .pointer("/agentCapabilities/loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mcp_json: Vec<Value> = mcp_servers.iter().map(AcpMcpServer::to_acp_json).collect();
        let cwd_str = self.inner.cwd.to_string_lossy().into_owned();

        let loaded = match resume_session_id.filter(|_| supports_load) {
            Some(prev) => self
                .request(
                    "session/load",
                    json!({
                        "sessionId": prev,
                        "cwd": cwd_str,
                        "mcpServers": mcp_json,
                    }),
                )
                .await
                .ok()
                .map(|res| {
                    let id = res.get("sessionId").and_then(Value::as_str);
                    (id.unwrap_or(prev).to_string(), res)
                }),
            None => None,
        };
        let (session_id, session) = match loaded {
            Some(loaded) => loaded,
            None => {
                let res = self
                    .request(
                        "session/new",
                        json!({
                            "cwd": cwd_str,
                            "mcpServers": mcp_json,
                        }),
                    )
                    .await
                    .context("ACP session/new failed")?;
                (extract_session_id(&res)?, res)
            }
        };
        // Before `ready`, so the first prompt already runs with the choice.
        self.select_model_and_effort(&session_id, &session, model, effort)
            .await;

        if let Ok(mut guard) = self.inner.session_id.lock() {
            *guard = Some(session_id.clone());
        }
        self.inner.ready.store(true, Ordering::SeqCst);
        self.inner.ready_notify.notify_waiters();

        let _ = self.inner.events.send(AcpEvent::SessionReady {
            tag: self.inner.tag.clone(),
            session_id,
            agent_name,
            agent_version,
        });
        Ok(())
    }

    /// Apply the chosen model and effort through the session's config options.
    /// A choice the agent does not offer is reported, never fatal.
    async fn select_model_and_effort(
        &self,
        session_id: &str,
        session: &Value,
        model: Option<&str>,
        effort: EffortLevel,
    ) {
        let mut options = session.get("configOptions").cloned().unwrap_or_default();
        let effort_choices: Vec<&str> = match effort {
            EffortLevel::Default => Vec::new(),
            EffortLevel::Max => vec!["max", "xhigh", "high"],
            EffortLevel::XHigh => vec!["xhigh", "high"],
            other => vec![other.as_str()],
        };
        let wanted = [
            ("model", model.map(|m| vec![m]).unwrap_or_default()),
            ("thought_level", effort_choices),
        ];
        for (category, choices) in wanted {
            let Some(first) = choices.first() else {
                continue;
            };
            let problem = match find_config_choice(&options, category, &choices) {
                None => Some("not offered by this agent".to_string()),
                Some(choice) if choice.current => None,
                Some(choice) => {
                    let set = self.request(
                        "session/set_config_option",
                        json!({
                            "sessionId": session_id,
                            "configId": choice.config_id,
                            "value": choice.value,
                        }),
                    );
                    match tokio::time::timeout(CONFIG_OPTION_TIMEOUT, set).await {
                        Ok(Ok(res)) => {
                            // The offered efforts depend on the model.
                            if let Some(updated) = res.get("configOptions") {
                                options = updated.clone();
                            }
                            None
                        }
                        Ok(Err(err)) => Some(format!("{err:#}")),
                        Err(_) => Some("no answer from the agent".to_string()),
                    }
                }
            };
            if let Some(problem) = problem {
                let _ = self.inner.events.send(AcpEvent::Notice {
                    tag: self.inner.tag.clone(),
                    text: format!("{category} '{first}' was not applied: {problem}"),
                });
            }
        }
    }

    async fn write_json(&self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        let mut guard = self.inner.stdin.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| anyhow!("ACP agent stdin is closed"))?;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .inner
                .pending
                .lock()
                .map_err(|_| anyhow!("pending map poisoned"))?;
            map.insert(id, tx);
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_json(&msg).await {
            if let Ok(mut map) = self.inner.pending.lock() {
                map.remove(&id);
            }
            return Err(err);
        }
        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Err(anyhow!("{method}: {err}")),
            Err(_) => Err(anyhow!("{method}: ACP agent closed before replying")),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_json(&msg).await
    }

    async fn read_stdout_loop(&self, stdout: tokio::process::ChildStdout) {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                // Some adapters log plain lines to stdout; forward softly as stderr.
                let _ = self.inner.events.send(AcpEvent::Stderr {
                    tag: self.inner.tag.clone(),
                    line: trimmed.to_string(),
                });
                continue;
            };
            self.handle_incoming(value).await;
        }

        // Process stdout closed — reap child and fail any in-flight RPCs.
        let mut exit_code: Option<i32> = None;
        let mut success = false;
        {
            let mut guard = self.inner.child.lock().await;
            if let Some(child) = guard.as_mut()
                && let Ok(status) = child.wait().await
            {
                exit_code = status.code();
                success = status.success();
            }
        }
        self.inner.alive.store(false, Ordering::SeqCst);
        self.inner.busy.store(false, Ordering::SeqCst);
        if let Ok(mut ec) = self.inner.exit_code.lock() {
            *ec = exit_code;
        }
        if let Ok(mut map) = self.inner.pending.lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("ACP agent exited".to_string()));
            }
        }
        self.inner.ready_notify.notify_waiters();
        let _ = self.inner.events.send(AcpEvent::Exited {
            tag: self.inner.tag.clone(),
            exit_code,
            success,
        });
    }

    async fn handle_incoming(&self, msg: Value) {
        let has_method = msg.get("method").and_then(Value::as_str).is_some();
        let has_id = msg.get("id").is_some() && !msg["id"].is_null();

        if !has_method && has_id {
            // Response to one of our outgoing requests.
            if let Some(id) = msg["id"].as_u64() {
                let tx = self
                    .inner
                    .pending
                    .lock()
                    .ok()
                    .and_then(|mut m| m.remove(&id));
                if let Some(tx) = tx {
                    if let Some(err) = msg.get("error") {
                        let text = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("ACP JSON-RPC error")
                            .to_string();
                        let _ = tx.send(Err(text));
                    } else {
                        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            return;
        }

        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        if has_id {
            // Agent -> Client JSON-RPC request. Handle asynchronously so we
            // never block reading stdout (e.g. while waiting for user approval).
            let id = msg["id"].clone();
            let h = self.clone();
            let method = method.to_string();
            tokio::spawn(async move {
                let reply = h.handle_agent_request(&method, params).await;
                let envelope = match reply {
                    Ok(result) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    }),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message },
                    }),
                };
                let _ = h.write_json(&envelope).await;
            });
        } else {
            // Agent -> Client notification.
            self.handle_notification(method, params);
        }
    }

    fn handle_notification(&self, method: &str, params: Value) {
        if method != "session/update" {
            return;
        }
        let update = params.get("update").unwrap_or(&params);
        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(text) = extract_content_text(update) {
                    let _ = self.inner.events.send(AcpEvent::MessageChunk {
                        tag: self.inner.tag.clone(),
                        text,
                    });
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = extract_content_text(update) {
                    let _ = self.inner.events.send(AcpEvent::ThoughtChunk {
                        tag: self.inner.tag.clone(),
                        text,
                    });
                }
            }
            "tool_call" | "tool_call_update" => {
                let call_id = update
                    .get("toolCallId")
                    .or_else(|| update.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("call")
                    .to_string();
                let title = update
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Tool call")
                    .to_string();
                let tool_kind = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("other")
                    .to_string();
                let status = update
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or(if kind == "tool_call" {
                        "in_progress"
                    } else {
                        "completed"
                    })
                    .to_string();
                let path = update
                    .pointer("/locations/0/path")
                    .or_else(|| update.pointer("/rawInput/path"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let detail = extract_tool_detail(update);
                let _ = self.inner.events.send(AcpEvent::ToolCall {
                    tag: self.inner.tag.clone(),
                    call_id,
                    title,
                    kind: tool_kind,
                    status,
                    detail,
                    path,
                });
            }
            "plan" => {
                let entries: Vec<(String, String)> = update
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                let content = item.get("content").and_then(Value::as_str)?;
                                let status = item
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("pending");
                                Some((content.to_string(), status.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !entries.is_empty() {
                    let _ = self.inner.events.send(AcpEvent::Plan {
                        tag: self.inner.tag.clone(),
                        entries,
                    });
                }
            }
            _ => {}
        }
    }

    async fn handle_agent_request(
        &self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, (i32, String)> {
        match method {
            "session/request_permission" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.session_id())
                    .unwrap_or_default();
                let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
                let title = tool_call
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Agent permission request")
                    .to_string();
                let tool_name = tool_call
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let kind = tool_call
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("other")
                    .to_string();
                let path = tool_call
                    .pointer("/locations/0/path")
                    .or_else(|| tool_call.pointer("/rawInput/path"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let detail = extract_tool_detail(tool_call);
                let options: Vec<PermissionOption> = params
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|o| {
                                let option_id = o
                                    .get("optionId")
                                    .or_else(|| o.get("id"))
                                    .and_then(Value::as_str)?
                                    .to_string();
                                let name = o
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or(&option_id)
                                    .to_string();
                                let kind = o
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("allow_once")
                                    .to_string();
                                Some(PermissionOption {
                                    option_id,
                                    name,
                                    kind,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let (reply_tx, reply_rx) = oneshot::channel();
                if self
                    .inner
                    .events
                    .send(AcpEvent::PermissionRequested {
                        tag: self.inner.tag.clone(),
                        session_id,
                        tool_name,
                        title,
                        detail,
                        path,
                        kind,
                        options,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Ok(AcpPermissionOutcome::Cancelled.to_acp_json());
                }
                let outcome = reply_rx.await.unwrap_or(AcpPermissionOutcome::Cancelled);
                Ok(outcome.to_acp_json())
            }
            "fs/read_text_file" => {
                let raw_path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (-32602, "missing path".to_string()))?;
                let resolved = resolve_scoped_path(&self.inner.cwd, raw_path)
                    .map_err(|e| (-32000, e.to_string()))?;
                let content = tokio::fs::read_to_string(&resolved)
                    .await
                    .map_err(|e| (-32000, format!("read failed: {e}")))?;
                let line_start = params
                    .get("line")
                    .and_then(Value::as_u64)
                    .map(|n| n.saturating_sub(1) as usize);
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                let out = match (line_start, limit) {
                    (None, None) => content,
                    (start, lim) => {
                        let start = start.unwrap_or(0);
                        let lines: Vec<&str> = content.lines().skip(start).collect();
                        let slice = match lim {
                            Some(n) => &lines[..n.min(lines.len())],
                            None => &lines[..],
                        };
                        slice.join("\n")
                    }
                };
                Ok(json!({ "content": out }))
            }
            "fs/write_text_file" => {
                let raw_path = params
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (-32602, "missing path".to_string()))?;
                let content = params
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| (-32602, "missing content".to_string()))?;
                let policy = self
                    .inner
                    .permission_policy
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(PermissionPolicy::ReadOnly);
                let scope = self.inner.scope.lock().ok().and_then(|g| g.clone());
                let resolved = resolve_scoped_path(&self.inner.cwd, raw_path)
                    .map_err(|e| (-32000, e.to_string()))?;
                enforce_fs_write_policy(
                    policy,
                    scope.as_ref(),
                    &self.inner.cwd,
                    &resolved,
                    raw_path,
                )
                .map_err(|e| (-32000, e))?;
                if let Some(parent) = resolved.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|e| (-32000, format!("mkdir failed: {e}")))?;
                }
                tokio::fs::write(&resolved, content)
                    .await
                    .map_err(|e| (-32000, format!("write failed: {e}")))?;
                Ok(json!({}))
            }
            other => Err((-32601, format!("unsupported client method '{other}'"))),
        }
    }
}

fn extract_session_id(val: &Value) -> Result<String> {
    val.get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("ACP session/new reply did not contain sessionId: {val}"))
}

fn extract_content_text(update: &Value) -> Option<String> {
    if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(text) = update.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(arr) = update.get("content").and_then(Value::as_array) {
        let joined: String = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn extract_tool_detail(obj: &Value) -> Option<String> {
    if let Some(raw) = obj.get("rawInput")
        && !raw.is_null()
    {
        if let Some(cmd) = raw.get("command").and_then(Value::as_str) {
            return Some(cmd.to_string());
        }
        if let Some(s) = raw.as_str() {
            return Some(s.to_string());
        }
        let s = raw.to_string();
        if s != "{}" {
            return Some(s.chars().take(240).collect());
        }
    }
    if let Some(out) = obj.get("rawOutput")
        && !out.is_null()
    {
        if let Some(s) = out.as_str() {
            return Some(s.chars().take(240).collect());
        }
        let s = out.to_string();
        if s != "{}" {
            return Some(s.chars().take(240).collect());
        }
    }
    None
}

#[derive(Clone, Copy)]
enum GlobToken {
    Literal(char),
    /// `?` or a single non-slash character.
    AnyChar,
    /// `*`: zero or more non-slash characters.
    Star,
    /// `**`: zero or more arbitrary characters including `/`.
    DoubleStar,
    /// `**/`: zero or more path segments (including zero directories).
    DirGlob,
}

/// Iterative O(P * T) glob match supporting `*`, `**`, `**/`, and `?`.
/// `**/` matches zero or more path segments so `**/.env` matches both root
/// `.env` and nested `a/b/.env`.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pchars: Vec<char> = pattern.chars().collect();
    let mut tokens: Vec<GlobToken> = Vec::new();
    let mut i = 0;
    while i < pchars.len() {
        match pchars[i] {
            '*' => {
                if i + 1 < pchars.len() && pchars[i + 1] == '*' {
                    let mut j = i + 1;
                    while j + 1 < pchars.len() && pchars[j + 1] == '*' {
                        j += 1;
                    }
                    if j + 1 < pchars.len() && pchars[j + 1] == '/' {
                        tokens.push(GlobToken::DirGlob);
                        i = j + 2;
                    } else {
                        tokens.push(GlobToken::DoubleStar);
                        i = j + 1;
                    }
                } else {
                    tokens.push(GlobToken::Star);
                    i += 1;
                }
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                i += 1;
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
    }
    let t: Vec<char> = text.chars().collect();
    let n = t.len();
    let mut prev = vec![false; n + 1];
    prev[0] = true;
    for tok in tokens {
        let mut cur = vec![false; n + 1];
        match tok {
            GlobToken::Literal(c) => {
                for j in 1..=n {
                    cur[j] = prev[j - 1] && t[j - 1] == c;
                }
            }
            GlobToken::AnyChar => {
                for j in 1..=n {
                    cur[j] = prev[j - 1] && t[j - 1] != '/';
                }
            }
            GlobToken::Star => {
                cur[0] = prev[0];
                for j in 1..=n {
                    cur[j] = prev[j] || (cur[j - 1] && t[j - 1] != '/');
                }
            }
            GlobToken::DoubleStar => {
                cur[0] = prev[0];
                for j in 1..=n {
                    cur[j] = prev[j] || cur[j - 1];
                }
            }
            GlobToken::DirGlob => {
                cur[0] = prev[0];
                let mut any_start = prev[0];
                for j in 1..=n {
                    any_start |= prev[j];
                    cur[j] = prev[j] || (t[j - 1] == '/' && any_start);
                }
            }
        }
        prev = cur;
    }
    prev[n]
}

/// Lexical scope-pattern match against a path relative to the workspace root.
/// Supports entries like `src/**`, `crates/api`, exact paths, and globs such
/// as `*.env` (matched against the basename) or `src/*.rs`.
pub fn scope_pattern_matches(pattern: &str, rel: &str) -> bool {
    let raw = pattern.trim();
    if raw.is_empty() {
        return false;
    }
    let rel = rel.trim_start_matches("./").trim_start_matches('/');
    let pat = raw.trim_start_matches("./").trim_start_matches('/');
    // Preserve compatibility for directory-prefix patterns without wildcards.
    if !pat.contains('*') && !pat.contains('?') {
        let dir = pat.trim_end_matches("/**").trim_end_matches('/');
        if dir.is_empty() {
            return true;
        }
        if pat.ends_with("/**") {
            return rel == dir || rel.starts_with(&format!("{dir}/"));
        }
        return rel == dir || rel.starts_with(&format!("{dir}/"));
    }
    if pat.contains('/') {
        // `src/**` should also match the directory itself.
        if pat.ends_with("/**") {
            let dir = pat.trim_end_matches("/**");
            if glob_match(dir, rel) {
                return true;
            }
        }
        glob_match(pat, rel)
    } else {
        // Patterns without a slash (e.g. `*.env`) match the file basename.
        let base = rel.rsplit('/').next().unwrap_or(rel);
        glob_match(pat, base)
    }
}

/// Policy gate for ACP legacy `fs/write_text_file`. ReadOnly and AskUser
/// reject direct writes (the agent must ask the user through a permission
/// request), and AutoInWorktree/AutoAll remain bounded by the task scope.
pub fn enforce_fs_write_policy(
    policy: PermissionPolicy,
    scope: Option<&TaskScope>,
    cwd: &Path,
    resolved: &Path,
    raw_path: &str,
) -> std::result::Result<(), String> {
    if matches!(
        policy,
        PermissionPolicy::ReadOnly | PermissionPolicy::AskUser
    ) {
        return Err(
            "fs/write_text_file rejected by task permission policy (requires user approval or read-only)"
                .to_string(),
        );
    }
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let rel = resolved
        .strip_prefix(&root)
        .unwrap_or(resolved)
        .to_string_lossy()
        .replace('\\', "/");
    if let Some(scope) = scope {
        if !scope.readonly.is_empty()
            && scope
                .readonly
                .iter()
                .any(|pat| scope_pattern_matches(pat, &rel))
        {
            return Err(format!(
                "fs/write_text_file rejected: '{raw_path}' is outside the task's writable scope"
            ));
        }
        if !scope.writable.is_empty()
            && !scope
                .writable
                .iter()
                .any(|pat| scope_pattern_matches(pat, &rel))
        {
            return Err(format!(
                "fs/write_text_file rejected: '{raw_path}' is outside the task's writable scope"
            ));
        }
    }
    Ok(())
}

pub fn resolve_scoped_path(cwd: &Path, raw_path: &str) -> Result<PathBuf> {
    let candidate = Path::new(raw_path);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    // Normalize lexical components so non-existent targets can still be checked.
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    // Canonicalize the deepest existing ancestor to handle macOS `/var` -> `/private/var`.
    let mut probe = normalized.clone();
    let mut tail = Vec::new();
    while !probe.exists() {
        if let Some(name) = probe.file_name() {
            tail.push(name.to_os_string());
            if !probe.pop() {
                break;
            }
        } else {
            break;
        }
    }
    let mut final_path = probe.canonicalize().unwrap_or(probe);
    for name in tail.into_iter().rev() {
        final_path.push(name);
    }
    if !final_path.starts_with(&root) {
        return Err(anyhow!(
            "path '{}' escapes session workspace '{}'",
            raw_path,
            root.display()
        ));
    }
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    /// Minimal mock ACP agent implemented as a tiny Python script (or skipped
    /// if python3 is unavailable) to verify the real JSON-RPC stdio wire format.
    const MOCK_ACP_PY: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

chosen = {"m": "small", "effort": "low"}

def config():
    # Efforts depend on the model; the model list is grouped.
    efforts = ["low", "high"] if chosen["m"] == "big" else ["low"]
    return [
        {"id": "m", "category": "model", "currentValue": chosen["m"], "options": [
            {"group": "g", "name": "G", "options": [
                {"value": "small", "name": "Small"}, {"value": "big", "name": "Big"}]}]},
        {"id": "effort", "category": "thought_level", "currentValue": chosen["effort"],
         "options": [{"value": e, "name": e} for e in efforts]},
    ]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {
                "protocolVersion": 1,
                "agentInfo": {"name": "mock-acp", "version": "1.0"},
                "agentCapabilities": {"loadSession": True}
            }
        })
    elif method == "session/new":
        mcps = params.get("mcpServers") or []
        names = [m.get("name") for m in mcps]
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {"sessionId": "sess-" + ("+".join(names) or "none"), "configOptions": config()}
        })
    elif method == "session/set_config_option":
        chosen[params["configId"]] = params["value"]
        send({"jsonrpc": "2.0", "id": mid, "result": {"configOptions": config()}})
    elif method == "session/load":
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {"sessionId": params.get("sessionId")}
        })
    elif method == "session/prompt":
        sid = params.get("sessionId")
        prompt_text = params["prompt"][0]["text"]
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking..."}
                }
            }
        })
        if "ask_perm" in prompt_text:
            send({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "session/request_permission",
                "params": {
                    "sessionId": sid,
                    "toolCall": {
                        "toolCallId": "tc-1",
                        "title": "Edit src/main.rs",
                        "kind": "edit",
                        "locations": [{"path": "src/main.rs"}]
                    },
                    "options": [
                        {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                    ]
                }
            })
            resp_line = sys.stdin.readline()
            resp = json.loads(resp_line)
            outcome = resp["result"]["outcome"]["outcome"]
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "perm=" + outcome + " " + chosen["m"] + "/" + chosen["effort"]}
                    }
                }
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "echo:" + prompt_text}
                    }
                }
            })
        send({
            "jsonrpc": "2.0",
            "id": mid,
            "result": {"stopReason": "end_turn"}
        })
    elif method == "session/cancel":
        pass
"#;

    #[test]
    fn scoped_path_blocks_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let inside = resolve_scoped_path(tmp.path(), "src/lib.rs").unwrap();
        assert!(inside.ends_with("src/lib.rs"));
        assert!(resolve_scoped_path(tmp.path(), "../../etc/passwd").is_err());
    }

    #[tokio::test]
    async fn full_acp_handshake_prompt_and_permission_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock_acp.py");
        tokio::fs::write(&script, MOCK_ACP_PY).await.unwrap();

        let (tx, mut rx) = unbounded_channel();
        let handle = AcpHandle::spawn(
            AcpSpawnRequest {
                tag: "tab-acp-1".into(),
                program: "python3".into(),
                args: vec!["-u".into(), script.to_string_lossy().into_owned()],
                cwd: tmp.path().to_path_buf(),
                env: vec![],
                mcp_servers: vec![AcpMcpServer::Http {
                    name: "konsol".into(),
                    url: "http://127.0.0.1:7777/mcp?task=task-1".into(),
                    headers: vec![("X-Konsol-Task-Id".into(), "task-1".into())],
                }],
                resume_session_id: None,
                client_version: "0.2.0-test".into(),
                permission_policy: PermissionPolicy::AutoInWorktree,
                scope: None,
                model: Some("big".into()),
                effort: EffortLevel::Max,
            },
            tx,
        )
        .unwrap();

        assert!(
            handle.pid().is_some(),
            "ACP handle must expose the adapter subprocess PID for task stats"
        );
        // Send prompt immediately without any startup delay — AcpHandle waits for ready.
        handle.send_prompt("please ask_perm".into());

        let mut got_ready = false;
        let mut got_thought = false;
        let mut got_message = String::new();
        let mut got_done = false;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !got_done {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for ACP event")
                .expect("channel closed");
            match ev {
                AcpEvent::SessionReady {
                    session_id,
                    agent_name,
                    ..
                } => {
                    assert_eq!(session_id, "sess-konsol");
                    assert_eq!(agent_name.as_deref(), Some("mock-acp"));
                    got_ready = true;
                }
                AcpEvent::ThoughtChunk { text, .. } => {
                    assert!(text.contains("thinking"));
                    got_thought = true;
                }
                AcpEvent::PermissionRequested {
                    title,
                    path,
                    options,
                    reply,
                    ..
                } => {
                    assert_eq!(title, "Edit src/main.rs");
                    assert_eq!(path.as_deref(), Some("src/main.rs"));
                    let opt = options[0].option_id.clone();
                    let _ = reply.send(AcpPermissionOutcome::Selected { option_id: opt });
                }
                AcpEvent::MessageChunk { text, .. } => {
                    got_message.push_str(&text);
                }
                AcpEvent::PromptCompleted { stop_reason, .. } => {
                    assert_eq!(stop_reason, "end_turn");
                    got_done = true;
                }
                AcpEvent::PromptFailed { error, .. } => panic!("prompt failed: {error}"),
                AcpEvent::SessionFailed { error, .. } => panic!("session failed: {error}"),
                _ => {}
            }
        }

        assert!(got_ready);
        assert!(got_thought);
        assert_eq!(got_message, "perm=selected big/high");
        assert!(got_done);
        handle.kill();
    }
    #[test]
    fn fs_write_policy_and_scope_patterns_enforce_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let resolved = resolve_scoped_path(root, "src/main.rs").unwrap();
        assert!(
            enforce_fs_write_policy(
                PermissionPolicy::ReadOnly,
                None,
                root,
                &resolved,
                "src/main.rs"
            )
            .is_err()
        );
        assert!(
            enforce_fs_write_policy(
                PermissionPolicy::AskUser,
                None,
                root,
                &resolved,
                "src/main.rs"
            )
            .is_err()
        );
        assert!(
            enforce_fs_write_policy(
                PermissionPolicy::AutoInWorktree,
                None,
                root,
                &resolved,
                "src/main.rs"
            )
            .is_ok()
        );
        let scope = TaskScope {
            readonly: vec!["docs/**".into()],
            writable: vec!["src/**".into()],
        };
        assert!(
            enforce_fs_write_policy(
                PermissionPolicy::AutoInWorktree,
                Some(&scope),
                root,
                &resolved,
                "src/main.rs"
            )
            .is_ok()
        );
        let outside = resolve_scoped_path(root, "tests/t.rs").unwrap();
        assert!(
            enforce_fs_write_policy(
                PermissionPolicy::AutoAll,
                Some(&scope),
                root,
                &outside,
                "tests/t.rs"
            )
            .is_err()
        );
        assert!(resolve_scoped_path(root, "src/../../etc/passwd").is_err());
        assert!(scope_pattern_matches("src/**", "src/a/b.rs"));
        assert!(!scope_pattern_matches("src/**", "srcx/a.rs"));
        assert!(scope_pattern_matches("*.env", ".env"));
        assert!(scope_pattern_matches("*.env", "config/prod.env"));
        assert!(!scope_pattern_matches("*.env", "config/prod.env.local"));
        assert!(scope_pattern_matches("src/*.rs", "src/lib.rs"));
        assert!(!scope_pattern_matches("src/*.rs", "src/nested/lib.rs"));
        assert!(scope_pattern_matches("**/.env", ".env"));
        assert!(scope_pattern_matches("**/.env", "a/b/.env"));
        assert!(scope_pattern_matches("**/*.env", ".env"));
        assert!(scope_pattern_matches("**/*.env", "a/b/prod.env"));
        assert!(!scope_pattern_matches("**/.env", "a/b/.env.local"));
        let pathological = "**/**/**/**/**/**/**/**/**/**x";
        assert!(!scope_pattern_matches(
            pathological,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
    }

    #[tokio::test]
    async fn waiting_prompts_can_be_reordered_and_withdrawn() {
        const AGENT: &str = r#"
import json, sys
def send(o): sys.stdout.write(json.dumps(dict(o, jsonrpc="2.0")) + "\n"); sys.stdout.flush()
turn = None
for line in sys.stdin:
    m = json.loads(line); method = m.get("method")
    if method == "initialize": send({"id": m["id"], "result": {"protocolVersion": 1}})
    elif method == "session/new": send({"id": m["id"], "result": {"sessionId": "s"}})
    elif method == "session/prompt":
        turn = m["id"]; text = m["params"]["prompt"][0]["text"]
        send({"method": "session/update", "params": {"sessionId": "s", "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})
    elif method == "session/cancel": send({"id": turn, "result": {"stopReason": "cancelled"}})
"#;
        let tmp = tempfile::tempdir().unwrap();
        let (tx, mut rx) = unbounded_channel();
        let request = AcpSpawnRequest {
            tag: "t".into(),
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), AGENT.into()],
            cwd: tmp.path().to_path_buf(),
            env: vec![],
            mcp_servers: vec![],
            resume_session_id: None,
            client_version: "test".into(),
            permission_policy: PermissionPolicy::AutoInWorktree,
            scope: None,
            model: None,
            effort: EffortLevel::Default,
        };
        let handle = AcpHandle::spawn(request, tx).unwrap();
        async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AcpEvent>) -> String {
            loop {
                let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv());
                if let AcpEvent::MessageChunk { text, .. } = event.await.unwrap().unwrap() {
                    return text;
                }
            }
        }
        handle.send_prompt("a".into());
        assert_eq!(next(&mut rx).await, "a");
        for text in ["b", "c", "d"] {
            handle.send_prompt(text.into());
        }
        let ids: Vec<u64> = handle.queued().into_iter().map(|q| q.0).collect();
        assert_eq!(ids.len(), 3);
        assert!(handle.prefer(ids[2]) && handle.withdraw(ids[1]));
        assert!(!handle.withdraw(ids[1]));
        handle.cancel();
        assert_eq!(next(&mut rx).await, "d");
        assert!(!handle.prefer(ids[2]), "already sent");
        handle.cancel();
        assert_eq!(next(&mut rx).await, "b");
        assert!(handle.is_busy() && handle.queued().is_empty());
        handle.cancel();
        let start = std::time::Instant::now();
        while handle.is_busy() {
            assert!(
                start.elapsed().as_secs() < 5,
                "a withdrawn prompt still counts"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn pictures_are_sent_and_other_files_are_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let picture = tmp.path().join("a b.PNG");
        std::fs::write(&picture, b"hello world").unwrap();
        let sent = attachment(&picture, true).await;
        assert_eq!(sent["type"], "image");
        assert_eq!(sent["mimeType"], "image/png");
        assert_eq!(sent["data"], "aGVsbG8gd29ybGQ=");
        // An agent that takes no pictures can still open the file.
        let link = attachment(&picture, false).await;
        assert_eq!(link["type"], "resource_link");
        assert_eq!(link["name"], "a b.PNG");
        assert!(link["uri"].as_str().unwrap().ends_with("/a%20b.PNG"));
        let gone = attachment(&tmp.path().join("gone.png"), true).await;
        assert_eq!(gone["type"], "resource_link");
    }
}

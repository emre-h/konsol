#![cfg_attr(test, allow(dead_code))]
//! Lightweight cross-platform system and process stats for the top bar and
//! the Deployed Tasks manager. Best-effort: any unavailable source becomes
//! None/empty instead of failing.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct ProcSample {
    pub pid: u32,
    pub ppid: u32,
    pub cpu_percent: f32,
    pub rss_bytes: u64,
    pub command: String,
    /// Process start marker from the snapshot (normalized `lstart`), used to
    /// verify the same process still owns a PID before signaling it.
    pub started_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListeningPort {
    pub pid: u32,
    pub port: u16,
    /// Normalized display endpoint, e.g. `localhost:3000` or `192.168.1.5:8080`.
    pub address: String,
    /// Short process name reported by the listener tool (`node`, `python3`, ...).
    pub process_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct SystemStats {
    pub cpu_percent: Option<f32>,
    pub mem_total_bytes: Option<u64>,
    pub mem_free_bytes: Option<u64>,
    pub mem_used_bytes: Option<u64>,
    pub gpu_percent: Option<f32>,
    pub gpu_name: Option<String>,
    pub processes: Vec<ProcSample>,
    pub listening_ports: Vec<ListeningPort>,
    /// By PID, only for listeners that were started from Konsol.
    pub listener_owners: HashMap<u32, ProcOwner>,
}

/// Run a helper command with a hard timeout so a stuck child can never hold
/// `sys_stats_pending` forever or leak a worker thread.
fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    let mut child = konsol_term::background_command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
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

pub fn collect() -> SystemStats {
    let mut stats = SystemStats::default();
    collect_processes(&mut stats);
    collect_listening_ports(&mut stats);
    collect_listener_owners(&mut stats);
    collect_memory(&mut stats);
    collect_cpu(&mut stats);
    collect_gpu(&mut stats);
    stats
}

/// Collect `root_pid` and all descendant PIDs from a process snapshot.
pub fn descendants(processes: &[ProcSample], root_pid: u32) -> std::collections::HashSet<u32> {
    let mut wanted = std::collections::HashSet::new();
    if root_pid == 0 || processes.is_empty() {
        return wanted;
    }
    wanted.insert(root_pid);
    let mut changed = true;
    while changed {
        changed = false;
        for p in processes {
            if wanted.contains(&p.ppid) && wanted.insert(p.pid) {
                changed = true;
            }
        }
    }
    wanted
}

/// Return how many parent hops separate `target_pid` from `root_pid` (`0` when
/// equal, `1` for direct child, etc.), or `None` if `target_pid` is not in
/// `root_pid`'s subtree.
pub fn depth_from_root(processes: &[ProcSample], root_pid: u32, target_pid: u32) -> Option<usize> {
    if root_pid == 0 || target_pid == 0 {
        return None;
    }
    if target_pid == root_pid {
        return Some(0);
    }
    let mut cur = target_pid;
    let mut visited = std::collections::HashSet::new();
    for depth in 1..=64 {
        if !visited.insert(cur) {
            return None;
        }
        let parent = processes.iter().find(|p| p.pid == cur).map(|p| p.ppid)?;
        if parent == root_pid {
            return Some(depth);
        }
        if parent == 0 || parent == cur {
            return None;
        }
        cur = parent;
    }
    None
}

/// Sum CPU/RSS for a process and all its descendants.
pub fn tree_usage(processes: &[ProcSample], root_pid: u32) -> (f32, u64) {
    let wanted = descendants(processes, root_pid);
    if wanted.is_empty() {
        return (0.0, 0);
    }
    let mut cpu = 0.0f32;
    let mut rss = 0u64;
    for p in processes {
        if wanted.contains(&p.pid) {
            cpu += p.cpu_percent;
            rss = rss.saturating_add(p.rss_bytes);
        }
    }
    (cpu, rss)
}

/// The Konsol tab and task a process was started from, by its environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcOwner {
    pub tab_id: Option<String>,
    pub task_id: Option<String>,
}

fn owner_from_env<'a>(entries: impl Iterator<Item = &'a str>) -> Option<ProcOwner> {
    let mut owner = ProcOwner::default();
    for entry in entries {
        if let Some(id) = entry.strip_prefix("KONSOL_TAB_ID=") {
            owner.tab_id.get_or_insert_with(|| id.to_string());
        } else if let Some(id) = entry.strip_prefix("KONSOL_TASK_ID=") {
            owner.task_id.get_or_insert_with(|| id.to_string());
        }
    }
    (owner != ProcOwner::default()).then_some(owner)
}

/// Parse `ps eww -o pid=,command=`, which appends the environment.
#[cfg(any(target_os = "macos", test))]
fn parse_ps_owners(out: &str) -> HashMap<u32, ProcOwner> {
    out.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            Some((pid, owner_from_env(words)?))
        })
        .collect()
}

/// Find the owners of the listeners. Associates daemonized/reparented ones
/// (e.g. `nohup npm run dev &`) with their tab/task. Too slow for drawing.
fn collect_listener_owners(stats: &mut SystemStats) {
    let mut pids: Vec<u32> = stats.listening_ports.iter().map(|l| l.pid).collect();
    pids.retain(|pid| *pid > 1);
    pids.sort_unstable();
    pids.dedup();
    if pids.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        stats.listener_owners = pids
            .into_iter()
            .filter_map(|pid| {
                let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
                let entries = raw.split(|b| *b == 0);
                let owner = owner_from_env(entries.filter_map(|e| std::str::from_utf8(e).ok()))?;
                Some((pid, owner))
            })
            .collect();
    }
    #[cfg(target_os = "macos")]
    {
        let list: Vec<String> = pids.iter().map(u32::to_string).collect();
        if let Some(out) = run_cmd("ps", &["eww", "-o", "pid=,command=", "-p", &list.join(",")]) {
            stats.listener_owners = parse_ps_owners(&out);
        }
    }
}

/// Produce a short, readable service label from a full process command line
/// (e.g. `/usr/bin/node /app/node_modules/.bin/next dev -p 3000` -> `next dev`,
/// `python3 -m http.server 8000` -> `python3 -m http.server`).
pub fn short_service_label(command: &str, fallback_name: &str) -> String {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if tokens.is_empty() {
        return fallback_name.trim().to_string();
    }
    let bin = basename(tokens[0]);
    let rest = &tokens[1..];
    // For script runtimes, lift the actual script / module name (e.g. vite, next, uvicorn).
    let bin_lower = bin.to_ascii_lowercase();
    let is_pkg_runner = matches!(bin_lower.as_str(), "npm" | "pnpm" | "yarn");
    if is_pkg_runner {
        if rest.first().is_some_and(|t| *t == "run")
            && let Some(script) = rest
                .get(1)
                .copied()
                .filter(|s| !s.starts_with('-') && !s.contains('/') && s.len() <= 16)
        {
            return format!("{bin} run {script}");
        }
        if let Some(sub) = rest
            .first()
            .copied()
            .filter(|s| !s.starts_with('-') && !s.contains('/') && s.len() <= 16)
        {
            return format!("{bin} {sub}");
        }
    }
    // For script runtimes, lift the actual script / module name (e.g. vite, next, uvicorn).
    let is_runtime = matches!(
        bin_lower.as_str(),
        "node"
            | "nodejs"
            | "bun"
            | "deno"
            | "python"
            | "python3"
            | "ruby"
            | "php"
            | "npx"
            | "pnpm"
            | "yarn"
            | "uv"
    );
    if is_runtime {
        // `python3 -m http.server 8000` -> `python3 -m http.server`
        if let Some(m_pos) = rest.iter().position(|t| *t == "-m")
            && let Some(module) = rest.get(m_pos + 1)
        {
            return format!("{bin} -m {}", basename(module));
        }
        // `node /path/to/next dev` -> `next dev`
        if let Some(script_idx) = rest.iter().position(|t| !t.starts_with('-')) {
            let script = basename(rest[script_idx]);
            if !script.is_empty() {
                if let Some(sub) = rest
                    .get(script_idx + 1)
                    .copied()
                    .filter(|s| !s.starts_with('-') && !s.contains('/') && s.len() <= 16)
                {
                    return format!("{script} {sub}");
                }
                return script.to_string();
            }
        }
    }
    if let Some(sub) = rest
        .first()
        .copied()
        .filter(|s| !s.starts_with('-') && !s.contains('/') && s.len() <= 16)
    {
        return format!("{bin} {sub}");
    }
    if !bin.is_empty() {
        bin.to_string()
    } else {
        fallback_name.trim().to_string()
    }
}

pub fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path).trim()
}

#[cfg(unix)]
fn normalize_ps_lstart(raw: &str) -> Option<String> {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Query the live process start marker for `pid` so kills never hit a reused PID.
#[cfg(unix)]
fn process_start_marker(pid: u32) -> Option<String> {
    if pid <= 1 {
        return None;
    }
    let pid_str = pid.to_string();
    let out = run_cmd("ps", &["-o", "lstart=", "-p", &pid_str])?;
    normalize_ps_lstart(&out)
}

#[cfg(unix)]
fn verify_process_identity(pid: u32, marker: &str, self_pid: u32) -> bool {
    if pid <= 1 || pid == self_pid || marker.is_empty() {
        return false;
    }
    process_start_marker(pid).as_deref() == Some(marker)
}

/// Terminate a spawned process and its descendants cleanly (SIGTERM, followed
/// by a background SIGKILL fallback if still alive). Never kills PID <= 1 or
/// Konsol itself, and re-verifies the captured process start marker before
/// every signal so a reused PID is never killed.
pub fn kill_process_tree(processes: &[ProcSample], root_pid: u32) -> bool {
    let self_pid = std::process::id();
    if root_pid <= 1 || root_pid == self_pid {
        return false;
    }

    #[cfg(unix)]
    {
        let mut pids: Vec<u32> = descendants(processes, root_pid)
            .into_iter()
            .filter(|&p| p > 1 && p != self_pid)
            .collect();
        if pids.is_empty() {
            pids.push(root_pid);
        }
        let mut targets: Vec<(u32, String)> = pids
            .into_iter()
            .filter_map(|pid| {
                let marker = processes
                    .iter()
                    .find(|p| p.pid == pid)
                    .and_then(|p| normalize_ps_lstart(&p.started_at))
                    .or_else(|| process_start_marker(pid))?;
                verify_process_identity(pid, &marker, self_pid).then_some((pid, marker))
            })
            .collect();
        // Kill children before parents so parents don't respawn or orphan workers.
        targets.sort_by_key(|(p, _)| {
            std::cmp::Reverse(depth_from_root(processes, root_pid, *p).unwrap_or(0))
        });

        let mut any_signaled = false;
        for (pid, marker) in &targets {
            if !verify_process_identity(*pid, marker, self_pid) {
                continue;
            }
            let pid_str = pid.to_string();
            if Command::new("kill")
                .args(["-TERM", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                any_signaled = true;
            }
        }
        // Best-effort SIGKILL escalation after a short grace window so stuck
        // dev servers that trap SIGTERM are still guaranteed to exit.
        if !targets.is_empty() {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                for (pid, marker) in targets {
                    if !verify_process_identity(pid, &marker, self_pid) {
                        continue;
                    }
                    let pid_str = pid.to_string();
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid_str])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            });
        }
        any_signaled
    }
    #[cfg(target_os = "windows")]
    {
        let pid_str = root_pid.to_string();
        Command::new("taskkill")
            .args(["/PID", &pid_str, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (processes, root_pid, self_pid);
        false
    }
}

/// Normalize a raw listening socket address into `(display_endpoint, port)`.
/// Loopback and wildcard addresses (`127.0.0.1`, `0.0.0.0`, `*`, `::`, `::1`,
/// `[::]`, `[::1]`) are displayed as `localhost:<port>`.
pub fn normalize_listen_endpoint(raw: &str) -> Option<(String, u16)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (host_raw, port_str) = if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        let after = rest[close + 1..].strip_prefix(':')?;
        (host, after)
    } else {
        let colon = s.rfind(':')?;
        (&s[..colon], &s[colon + 1..])
    };
    let port = port_str.trim().parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    // Strip Linux scope/interface suffix like `127.0.0.1%lo` or `::1%lo`.
    let host = host_raw.split('%').next().unwrap_or(host_raw).trim();
    let is_local = matches!(
        host,
        "" | "*"
            | "0.0.0.0"
            | "127.0.0.1"
            | "::"
            | "::1"
            | "localhost"
            | "0:0:0:0:0:0:0:0"
            | "0:0:0:0:0:0:0:1"
    ) || host.starts_with("127.");
    let display = if is_local {
        format!("localhost:{port}")
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Some((display, port))
}

/// Parse `ss -H -ltnp` output (Linux) into listening sockets.
pub fn parse_ss_listeners(out: &str) -> Vec<ListeningPort> {
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        // `ss -H -ltnp`: State Recv-Q Send-Q LocalAddress:Port PeerAddress:Port Process...
        let local_col = if cols[0].eq_ignore_ascii_case("LISTEN") {
            cols[3]
        } else {
            continue;
        };
        let Some((address, port)) = normalize_listen_endpoint(local_col) else {
            continue;
        };
        let Some(users_pos) = line.find("users:(") else {
            continue;
        };
        let mut rest = &line[users_pos + "users:(".len()..];
        while let Some(pid_pos) = rest.find("pid=") {
            let before_pid = &rest[..pid_pos];
            // Extract process name from the closest `("name",` before `pid=`.
            let proc_name = before_pid
                .rsplit('"')
                .nth(1)
                .unwrap_or("")
                .trim()
                .to_string();
            let after_pid = &rest[pid_pos + 4..];
            let pid_digits: String = after_pid
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(pid) = pid_digits.parse::<u32>()
                && pid > 0
                && seen.insert((pid, port))
            {
                results.push(ListeningPort {
                    pid,
                    port,
                    address: address.clone(),
                    process_name: proc_name,
                });
            }
            rest = &after_pid[pid_digits.len()..];
        }
    }
    results
}

/// Parse `lsof -nP -iTCP -sTCP:LISTEN -F pcn` output (macOS / Linux fallback).
pub fn parse_lsof_listeners(out: &str) -> Vec<ListeningPort> {
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur_pid: u32 = 0;
    let mut cur_name = String::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            cur_pid = rest.trim().parse::<u32>().unwrap_or(0);
            cur_name.clear();
        } else if let Some(rest) = line.strip_prefix('c') {
            cur_name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix('n')
            && cur_pid > 0
            && let Some((address, port)) = normalize_listen_endpoint(rest)
            && seen.insert((cur_pid, port))
        {
            results.push(ListeningPort {
                pid: cur_pid,
                port,
                address,
                process_name: cur_name.clone(),
            });
        }
    }
    results
}

#[cfg(any(target_os = "windows", test))]
/// Parse `netstat -ano -p tcp` output (Windows) into listening sockets.
pub fn parse_netstat_listeners(out: &str) -> Vec<ListeningPort> {
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 || !cols[3].eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        let Ok(pid) = cols[4].parse::<u32>() else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        if let Some((address, port)) = normalize_listen_endpoint(cols[1])
            && seen.insert((pid, port))
        {
            results.push(ListeningPort {
                pid,
                port,
                address,
                process_name: String::new(),
            });
        }
    }
    results
}

#[cfg(target_os = "linux")]
fn collect_listening_ports(stats: &mut SystemStats) {
    if let Some(out) = run_cmd("ss", &["-H", "-ltnp"]) {
        stats.listening_ports = parse_ss_listeners(&out);
        return;
    }
    if let Some(out) = run_cmd("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"]) {
        stats.listening_ports = parse_lsof_listeners(&out);
    }
}

#[cfg(target_os = "macos")]
fn collect_listening_ports(stats: &mut SystemStats) {
    if let Some(out) = run_cmd("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"]) {
        stats.listening_ports = parse_lsof_listeners(&out);
    }
}

#[cfg(target_os = "windows")]
fn collect_listening_ports(stats: &mut SystemStats) {
    if let Some(out) = run_cmd("netstat", &["-ano", "-p", "tcp"]) {
        stats.listening_ports = parse_netstat_listeners(&out);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn collect_listening_ports(_stats: &mut SystemStats) {}

pub fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1}G", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.0}M", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0}K", b / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

pub fn format_stats_line(stats: &SystemStats) -> String {
    let mut parts = Vec::new();
    if let Some(cpu) = stats.cpu_percent {
        parts.push(format!("CPU {:.0}%", cpu.clamp(0.0, 100.0)));
    }
    if let (Some(used), Some(total), Some(free)) = (
        stats.mem_used_bytes,
        stats.mem_total_bytes,
        stats.mem_free_bytes,
    ) {
        parts.push(format!(
            "RAM {}/{} (free {})",
            format_bytes(used),
            format_bytes(total),
            format_bytes(free)
        ));
    } else if let (Some(total), Some(free)) = (stats.mem_total_bytes, stats.mem_free_bytes) {
        parts.push(format!(
            "RAM {}/{} free",
            format_bytes(free),
            format_bytes(total)
        ));
    }
    if let Some(gpu) = stats.gpu_percent {
        parts.push(format!("GPU {:.0}%", gpu.clamp(0.0, 100.0)));
    } else if stats.gpu_name.is_some() {
        parts.push("GPU n/a".to_string());
    }
    parts.join(" · ")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn collect_processes(stats: &mut SystemStats) {
    let Some(out) = run_cmd("ps", &["-axo", "pid=,ppid=,%cpu=,rss=,lstart=,args="]) else {
        return;
    };
    for line in out.lines() {
        let trimmed = line.trim_start();
        let mut it = trimmed.split_whitespace();
        let Some(pid_s) = it.next() else { continue };
        let Some(ppid_s) = it.next() else { continue };
        let Some(cpu_s) = it.next() else { continue };
        let Some(rss_s) = it.next() else { continue };
        let (Ok(pid), Ok(ppid), Ok(cpu), Ok(rss_kb)) = (
            pid_s.parse::<u32>(),
            ppid_s.parse::<u32>(),
            cpu_s.parse::<f32>(),
            rss_s.parse::<u64>(),
        ) else {
            continue;
        };
        // `lstart` is 5 whitespace-separated tokens (weekday month day time year).
        let started_at = (0..5)
            .filter_map(|_| it.next())
            .collect::<Vec<_>>()
            .join(" ");
        let command = it.collect::<Vec<_>>().join(" ");
        stats.processes.push(ProcSample {
            pid,
            ppid,
            cpu_percent: cpu,
            rss_bytes: rss_kb.saturating_mul(1024),
            command,
            started_at,
        });
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn collect_processes(stats: &mut SystemStats) {
    #[cfg(target_os = "windows")]
    {
        if let Some(out) = run_cmd("tasklist", &["/FO", "CSV", "/NH"]) {
            for line in out.lines() {
                let cols: Vec<&str> = line.trim().trim_matches('"').split("\",\"").collect();
                if cols.len() < 5 {
                    continue;
                }
                let Ok(pid) = cols[1].parse::<u32>() else {
                    continue;
                };
                let mem_kb: u64 = cols[4]
                    .replace(',', "")
                    .replace(" K", "")
                    .replace("K", "")
                    .trim()
                    .parse()
                    .unwrap_or(0);
                stats.processes.push(ProcSample {
                    pid,
                    ppid: 0,
                    cpu_percent: 0.0,
                    rss_bytes: mem_kb.saturating_mul(1024),
                    command: cols[0].to_string(),
                    started_at: String::new(),
                });
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone)]
struct VmStatPages {
    page_size: u64,
    free: u64,
    active: u64,
    inactive: u64,
    speculative: u64,
    wired: u64,
    compressed: u64,
    purgeable: u64,
}

#[cfg(target_os = "macos")]
impl Default for VmStatPages {
    fn default() -> Self {
        Self {
            page_size: 4096,
            free: 0,
            active: 0,
            inactive: 0,
            speculative: 0,
            wired: 0,
            compressed: 0,
            purgeable: 0,
        }
    }
}

#[cfg(target_os = "macos")]
fn parse_vm_stat(out: &str) -> VmStatPages {
    let mut v = VmStatPages::default();
    for line in out.lines() {
        let low = line.to_ascii_lowercase();
        let pages = line
            .split(':')
            .nth(1)
            .map(|s| s.trim().trim_end_matches('.'))
            .and_then(|s| s.parse::<u64>().ok());
        if low.contains("page size of") {
            if let Some(num) = line
                .split("page size of")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<u64>().ok())
            {
                v.page_size = num;
            }
        } else if low.starts_with("pages free:") {
            v.free = pages.unwrap_or(0);
        } else if low.starts_with("pages active:") {
            v.active = pages.unwrap_or(0);
        } else if low.starts_with("pages inactive:") {
            v.inactive = pages.unwrap_or(0);
        } else if low.starts_with("pages speculative:") {
            v.speculative = pages.unwrap_or(0);
        } else if low.starts_with("pages wired down:") {
            v.wired = pages.unwrap_or(0);
        } else if low.starts_with("pages occupied by compressor:") {
            v.compressed = pages.unwrap_or(0);
        } else if low.starts_with("pages purgeable:") {
            v.purgeable = pages.unwrap_or(0);
        }
    }
    v
}

/// Activity Monitor-like usage: active memory (excluding purgeable) + wired +
/// compressed. Reclaimable inactive/speculative/free pages are not reported as
/// "used", which avoids inflating usage on macOS.
#[cfg(target_os = "macos")]
fn activity_monitor_memory(
    v: &VmStatPages,
    total: Option<u64>,
) -> (Option<u64>, Option<u64>, Option<u64>) {
    let used_pages = v
        .active
        .saturating_sub(v.purgeable)
        .saturating_add(v.wired)
        .saturating_add(v.compressed);
    let used = used_pages.saturating_mul(v.page_size);
    let reclaimable = v
        .free
        .saturating_add(v.inactive)
        .saturating_add(v.speculative)
        .saturating_add(v.purgeable)
        .saturating_mul(v.page_size);
    let free = total.map(|t| t.saturating_sub(used)).unwrap_or(reclaimable);
    (Some(used), total, Some(free))
}

#[cfg(target_os = "macos")]
fn collect_memory(stats: &mut SystemStats) {
    let total = run_cmd("sysctl", &["-n", "hw.memsize"]).and_then(|s| s.trim().parse::<u64>().ok());
    let (mut used, mut total_out, mut free) = (None, total, None);
    if let Some(out) = run_cmd("vm_stat", &[]) {
        let parsed = parse_vm_stat(&out);
        (used, total_out, free) = activity_monitor_memory(&parsed, total);
    }
    stats.mem_total_bytes = total_out;
    stats.mem_used_bytes = used;
    stats.mem_free_bytes = free;
}

#[cfg(target_os = "linux")]
fn collect_memory(stats: &mut SystemStats) {
    let mut total_kb = None;
    let mut avail_kb = None;
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
            }
        }
    }
    whitelist_memory(
        stats,
        total_kb.map(|k| k.saturating_mul(1024)),
        avail_kb.map(|k| k.saturating_mul(1024)),
    );
}

#[cfg(target_os = "windows")]
fn collect_memory(stats: &mut SystemStats) {
    let mut total_kb = None;
    let mut free_kb = None;
    if let Some(out) = run_cmd(
        "wmic",
        &[
            "OS",
            "get",
            "TotalVisibleMemorySize,FreePhysicalMemory",
            "/value",
        ],
    ) {
        for line in out.lines() {
            if let Some(v) = line.strip_prefix("TotalVisibleMemorySize=") {
                total_kb = v.trim().parse::<u64>().ok();
            } else if let Some(v) = line.strip_prefix("FreePhysicalMemory=") {
                free_kb = v.trim().parse::<u64>().ok();
            }
        }
    }
    whitelist_memory(
        stats,
        total_kb.map(|k| k.saturating_mul(1024)),
        free_kb.map(|k| k.saturating_mul(1024)),
    );
}

#[cfg(not(target_os = "macos"))]
fn whitelist_memory(stats: &mut SystemStats, total: Option<u64>, free: Option<u64>) {
    stats.mem_total_bytes = total;
    stats.mem_free_bytes = free;
    stats.mem_used_bytes = match (total, free) {
        (Some(t), Some(f)) => Some(t.saturating_sub(f)),
        _ => None,
    };
}

#[cfg(target_os = "macos")]
mod mac_cpu {
    use std::sync::Mutex;

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_processor_info(
            host: u32,
            flavor: i32,
            out_processor_count: *mut u32,
            out_processor_info: *mut *mut u32,
            out_processor_info_cnt: *mut u32,
        ) -> i32;
        fn vm_deallocate(target_task: u32, address: usize, size: usize) -> i32;
        static mach_task_self_: u32;
    }

    const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
    /// Per-CPU (total ticks, idle ticks), both read as unsigned `natural_t`
    /// counters (`u32`) because the kernel counters wrap at `u32::MAX`.
    static PREV: Mutex<Option<Vec<(u32, u32)>>> = Mutex::new(None);

    pub fn cpu_busy_percent(prev: &[(u32, u32)], cur: &[(u32, u32)]) -> Option<f32> {
        if prev.is_empty() || prev.len() != cur.len() {
            return None;
        }
        let mut delta_total = 0u64;
        let mut delta_idle = 0u64;
        for ((prev_total, prev_idle), (cur_total, cur_idle)) in prev.iter().zip(cur.iter()) {
            delta_total = delta_total.saturating_add(cur_total.wrapping_sub(*prev_total) as u64);
            delta_idle = delta_idle.saturating_add(cur_idle.wrapping_sub(*prev_idle) as u64);
        }
        if delta_total == 0 || delta_idle > delta_total {
            return None;
        }
        let busy = delta_total.saturating_sub(delta_idle) as f64 / delta_total as f64 * 100.0;
        Some(busy.clamp(0.0, 100.0) as f32)
    }

    pub fn sample() -> Option<f32> {
        unsafe {
            let host = mach_host_self();
            let mut cpu_count = 0u32;
            let mut info: *mut u32 = std::ptr::null_mut();
            let mut info_count = 0u32;
            let kr = host_processor_info(
                host,
                PROCESSOR_CPU_LOAD_INFO,
                &mut cpu_count,
                &mut info,
                &mut info_count,
            );
            if kr != 0 || info.is_null() || cpu_count == 0 {
                return None;
            }
            let arr = std::slice::from_raw_parts(info, info_count as usize);
            let mut current: Vec<(u32, u32)> = Vec::with_capacity(cpu_count as usize);
            for c in 0..cpu_count as usize {
                let base = c * 4;
                if base + 4 > arr.len() {
                    break;
                }
                let user = arr[base]; // CPU_STATE_USER
                let system = arr[base + 1]; // CPU_STATE_SYSTEM
                let idl = arr[base + 2]; // CPU_STATE_IDLE
                let nice = arr[base + 3]; // CPU_STATE_NICE
                let total = user
                    .wrapping_add(system)
                    .wrapping_add(idl)
                    .wrapping_add(nice);
                current.push((total, idl));
            }
            let _ = vm_deallocate(
                mach_task_self_,
                info as usize,
                info_count as usize * std::mem::size_of::<u32>(),
            );
            if current.is_empty() {
                return None;
            }
            let mut guard = PREV.lock().ok()?;
            let pct = guard
                .as_deref()
                .and_then(|prev| cpu_busy_percent(prev, &current));
            *guard = Some(current);
            pct
        }
    }
}

#[cfg(target_os = "macos")]
fn collect_cpu(stats: &mut SystemStats) {
    // host_processor_info returns cumulative CPU ticks; take two samples for
    // the first delta and reuse the previous ticks on subsequent polls.
    if let Some(pct) = mac_cpu::sample() {
        stats.cpu_percent = Some(pct);
        return;
    }
    std::thread::sleep(Duration::from_millis(120));
    if let Some(pct) = mac_cpu::sample() {
        stats.cpu_percent = Some(pct);
        return;
    }
    fallback_cpu_from_processes(stats);
}

#[cfg(target_os = "linux")]
fn collect_cpu(stats: &mut SystemStats) {
    if let Some(out) = run_cmd("top", &["-bn1"]) {
        for line in out.lines() {
            if line.contains("Cpu(s):") || line.contains("%Cpu(s):") {
                let rest = line.split("Cpu(s):").nth(1).unwrap_or("");
                let mut nums = rest
                    .split(',')
                    .take(2)
                    .filter_map(|p| p.split_whitespace().next())
                    .filter_map(|s| s.parse::<f32>().ok());
                if let (Some(u), Some(s)) = (nums.next(), nums.next()) {
                    stats.cpu_percent = Some((u + s).clamp(0.0, 100.0));
                    return;
                }
            }
        }
    }
    fallback_cpu_from_processes(stats);
}

#[cfg(target_os = "windows")]
fn collect_cpu(stats: &mut SystemStats) {
    if let Some(out) = run_cmd("wmic", &["cpu", "get", "LoadPercentage", "/value"]) {
        for line in out.lines() {
            if let Some(v) = line.strip_prefix("LoadPercentage=")
                && let Ok(p) = v.trim().parse::<f32>()
            {
                stats.cpu_percent = Some(p.clamp(0.0, 100.0));
                return;
            }
        }
    }
    fallback_cpu_from_processes(stats);
}

fn fallback_cpu_from_processes(stats: &mut SystemStats) {
    if !stats.processes.is_empty() {
        let sum: f32 = stats.processes.iter().map(|p| p.cpu_percent).sum();
        if sum > 0.0 {
            stats.cpu_percent = Some(sum.clamp(0.0, 100.0));
        }
    }
}

fn collect_gpu(stats: &mut SystemStats) {
    #[cfg(not(target_os = "macos"))]
    if let Some(out) = run_cmd(
        "nvidia-smi",
        &[
            "--query-gpu=name,utilization.gpu",
            "--format=csv,noheader,nounits",
        ],
    ) && let Some(line) = out.lines().next()
    {
        let mut parts = line.split(',');
        if let Some(name) = parts.next() {
            stats.gpu_name = Some(name.trim().to_string());
        }
        if let Some(util) = parts.next().and_then(|s| s.trim().parse::<f32>().ok()) {
            stats.gpu_percent = Some(util.clamp(0.0, 100.0));
            return;
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(out) = run_cmd("ioreg", &["-r", "-d", "1", "-c", "IOAccelerator"])
        && let Some(pos) = out.find("\"Device Utilization %\"=")
    {
        let rest = &out[pos + "\"Device Utilization %\"=".len()..];
        if let Ok(num) = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .parse::<f32>()
        {
            stats.gpu_percent = Some(num.clamp(0.0, 100.0));
            if stats.gpu_name.is_none() {
                stats.gpu_name = Some("Apple GPU".to_string());
            }
        }
    }
    #[cfg(target_os = "linux")]
    if stats.gpu_percent.is_none()
        && let Ok(text) = std::fs::read_to_string("/sys/class/drm/card0/device/gpu_busy_percent")
        && let Ok(v) = text.trim().parse::<f32>()
    {
        stats.gpu_percent = Some(v.clamp(0.0, 100.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cpu_tick_counters_wrap_as_u32() {
        let prev = vec![(u32::MAX - 10, u32::MAX - 5)];
        let cur = vec![(9, 2)];
        let pct = mac_cpu::cpu_busy_percent(&prev, &cur).expect("wrapped delta");
        assert!((pct - 60.0).abs() < 0.01, "expected 60% busy, got {pct}");
        assert!(mac_cpu::cpu_busy_percent(&prev, &[]).is_none());
    }

    #[test]
    fn owners_are_read_from_the_environment_in_ps_output() {
        let out = "  12 node server.js HOME=/x KONSOL_TAB_ID=tab-1 KONSOL_TASK_ID=task-2\n\
                   \x20 34 postgres -D /data HOME=/y\n\
                   \x20 56 python3 KONSOL_TASK_ID=task-9\n";
        let owners = parse_ps_owners(out);
        assert_eq!(owners.len(), 2);
        assert_eq!(owners[&12].tab_id.as_deref(), Some("tab-1"));
        assert_eq!(owners[&12].task_id.as_deref(), Some("task-2"));
        assert_eq!(owners[&56].tab_id, None);
        assert_eq!(owners[&56].task_id.as_deref(), Some("task-9"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cpu_mach_delta_is_available() {
        let _ = mac_cpu::sample();
        std::thread::sleep(Duration::from_millis(120));
        let pct = mac_cpu::sample().expect("host_processor_info delta");
        assert!((0.0..=100.0).contains(&pct), "cpu pct out of range: {pct}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_memory_excludes_reclaimable_pages() {
        let sample = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
Pages free: 1000.\n\
Pages active: 3000.\n\
Pages inactive: 4000.\n\
Pages speculative: 500.\n\
Pages wired down: 800.\n\
Pages occupied by compressor: 200.\n\
Pages purgeable: 100.\n";
        let v = parse_vm_stat(sample);
        assert_eq!(v.page_size, 16384);
        assert_eq!(v.active, 3000);
        let total = 16384 * 10000;
        let (used, total_out, free) = activity_monitor_memory(&v, Some(total));
        let expected_pages = 3000u64 - 100 + 800 + 200;
        assert_eq!(used, Some(expected_pages * 16384));
        assert_eq!(total_out, Some(total));
        assert_eq!(free, Some(total - expected_pages * 16384));
        assert!(used.unwrap() < total - 16384 * (1000 + 4000 + 500));
    }

    #[test]
    fn tree_usage_sums_descendants_and_formats_stats() {
        let procs = vec![
            ProcSample {
                pid: 10,
                ppid: 1,
                cpu_percent: 5.0,
                rss_bytes: 1024 * 1024,
                command: "claude".into(),
                started_at: String::new(),
            },
            ProcSample {
                pid: 11,
                ppid: 10,
                cpu_percent: 7.5,
                rss_bytes: 2 * 1024 * 1024,
                command: "node /app/node_modules/.bin/next dev -p 3000".into(),
                started_at: String::new(),
            },
            ProcSample {
                pid: 12,
                ppid: 11,
                cpu_percent: 1.0,
                rss_bytes: 512 * 1024,
                command: "node worker.js".into(),
                started_at: String::new(),
            },
            ProcSample {
                pid: 20,
                ppid: 1,
                cpu_percent: 50.0,
                rss_bytes: 8 * 1024 * 1024,
                command: "other".into(),
                started_at: String::new(),
            },
        ];
        let (cpu, rss) = tree_usage(&procs, 10);
        assert!((cpu - 13.5).abs() < 0.01);
        assert_eq!(rss, 3 * 1024 * 1024 + 512 * 1024);
        assert_eq!(tree_usage(&procs, 0), (0.0, 0));
        assert_eq!(depth_from_root(&procs, 10, 10), Some(0));
        assert_eq!(depth_from_root(&procs, 10, 11), Some(1));
        assert_eq!(depth_from_root(&procs, 10, 12), Some(2));
        assert_eq!(depth_from_root(&procs, 10, 20), None);
        let stats = SystemStats {
            cpu_percent: Some(12.4),
            mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
            mem_free_bytes: Some(4 * 1024 * 1024 * 1024),
            mem_used_bytes: Some(12 * 1024 * 1024 * 1024),
            gpu_percent: Some(33.0),
            gpu_name: Some("GPU".into()),
            processes: Vec::new(),
            listening_ports: Vec::new(),
            listener_owners: HashMap::new(),
        };
        let line = format_stats_line(&stats);
        assert!(line.contains("CPU 12%"), "{line}");
        assert!(line.contains("RAM 12.0G/16.0G (free 4.0G)"), "{line}");
        assert!(line.contains("GPU 33%"), "{line}");
    }

    #[test]
    fn parses_ss_lsof_netstat_and_short_service_labels() {
        assert_eq!(
            normalize_listen_endpoint("127.0.0.1:3000"),
            Some(("localhost:3000".into(), 3000))
        );
        assert_eq!(
            normalize_listen_endpoint("[::1]:5173"),
            Some(("localhost:5173".into(), 5173))
        );
        assert_eq!(
            normalize_listen_endpoint("0.0.0.0:8080"),
            Some(("localhost:8080".into(), 8080))
        );
        assert_eq!(
            normalize_listen_endpoint("127.0.0.1%lo:3001"),
            Some(("localhost:3001".into(), 3001))
        );
        assert_eq!(
            normalize_listen_endpoint("*:4000"),
            Some(("localhost:4000".into(), 4000))
        );
        assert_eq!(
            normalize_listen_endpoint("192.168.1.10:9000"),
            Some(("192.168.1.10:9000".into(), 9000))
        );

        let ss_out = "\
LISTEN 0 511 127.0.0.1:3000 0.0.0.0:* users:((\"next-server\",pid=4242,fd=21))
LISTEN 0 511 [::1]:3000 [::]:* users:((\"next-server\",pid=4242,fd=22))
LISTEN 0 128 *:5173 *:* users:((\"node\",pid=5151,fd=18),(\"node\",pid=5152,fd=19))
LISTEN 0 128 0.0.0.0:8000 0.0.0.0:*
";
        let ss = parse_ss_listeners(ss_out);
        assert_eq!(ss.len(), 3);
        assert_eq!(ss[0].pid, 4242);
        assert_eq!(ss[0].port, 3000);
        assert_eq!(ss[0].address, "localhost:3000");
        assert_eq!(ss[0].process_name, "next-server");
        assert_eq!(ss[1].pid, 5151);
        assert_eq!(ss[1].port, 5173);
        assert_eq!(ss[2].pid, 5152);

        let lsof_out = "p4242\ncnode\nn127.0.0.1:3000\nn[::1]:3000\np9001\ncpython3\nn*:8000\n";
        let lsof = parse_lsof_listeners(lsof_out);
        assert_eq!(lsof.len(), 2);
        assert_eq!(lsof[0].pid, 4242);
        assert_eq!(lsof[0].address, "localhost:3000");
        assert_eq!(lsof[1].pid, 9001);
        assert_eq!(lsof[1].address, "localhost:8000");

        let netstat_out = "  TCP    0.0.0.0:3000    0.0.0.0:0    LISTENING    7777\n";
        let ns = parse_netstat_listeners(netstat_out);
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].pid, 7777);
        assert_eq!(ns[0].address, "localhost:3000");

        assert_eq!(
            short_service_label(
                "/usr/bin/node /app/node_modules/.bin/next dev -p 3000",
                "node"
            ),
            "next dev"
        );
        assert_eq!(
            short_service_label("python3 -m http.server 8000", "python3"),
            "python3 -m http.server"
        );
        assert_eq!(
            short_service_label("/usr/local/bin/vite --port 5173", "vite"),
            "vite"
        );
        assert_eq!(
            short_service_label("npm run dev -- --host", "node"),
            "npm run dev"
        );
    }
}

#![cfg_attr(test, allow(dead_code))]
//! Lightweight cross-platform system and process stats for the top bar and
//! the Deployed Tasks manager. Best-effort: any unavailable source becomes
//! None/empty instead of failing.

use std::process::Command;

#[derive(Debug, Clone, Default)]
pub struct ProcSample {
    pub pid: u32,
    pub ppid: u32,
    pub cpu_percent: f32,
    pub rss_bytes: u64,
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
}

fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn collect() -> SystemStats {
    let mut stats = SystemStats::default();
    collect_processes(&mut stats);
    collect_memory(&mut stats);
    collect_cpu(&mut stats);
    collect_gpu(&mut stats);
    stats
}

/// Sum CPU/RSS for a process and all its descendants.
pub fn tree_usage(processes: &[ProcSample], root_pid: u32) -> (f32, u64) {
    if root_pid == 0 || processes.is_empty() {
        return (0.0, 0);
    }
    let mut wanted = std::collections::HashSet::new();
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
    let Some(out) = run_cmd("ps", &["-axo", "pid=,ppid=,%cpu=,rss=,comm="]) else {
        return;
    };
    for line in out.lines() {
        let mut it = line.split_whitespace();
        let Some(pid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(cpu) = it.next().and_then(|s| s.parse::<f32>().ok()) else {
            continue;
        };
        let Some(rss_kb) = it.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let _ = it.count();
        stats.processes.push(ProcSample {
            pid,
            ppid,
            cpu_percent: cpu,
            rss_bytes: rss_kb.saturating_mul(1024),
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
                });
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn collect_memory(stats: &mut SystemStats) {
    let total = run_cmd("sysctl", &["-n", "hw.memsize"]).and_then(|s| s.trim().parse::<u64>().ok());
    let mut page_size = 4096u64;
    let mut free_pages = 0u64;
    if let Some(out) = run_cmd("vm_stat", &[]) {
        for line in out.lines() {
            let low = line.to_ascii_lowercase();
            if low.contains("page size of")
                && let Some(num) = line
                    .split("page size of")
                    .nth(1)
                    .and_then(|s| s.split_whitespace().next())
                    .and_then(|s| s.parse::<u64>().ok())
            {
                page_size = num;
            } else if (low.starts_with("pages free:")
                || low.starts_with("pages inactive:")
                || low.starts_with("pages speculative:"))
                && let Some(num) = line
                    .split(':')
                    .nth(1)
                    .map(|s| s.trim().trim_end_matches('.'))
                    .and_then(|s| s.parse::<u64>().ok())
            {
                free_pages = free_pages.saturating_add(num);
            }
        }
    }
    whitelist_memory(stats, total, Some(free_pages.saturating_mul(page_size)));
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

fn whitelist_memory(stats: &mut SystemStats, total: Option<u64>, free: Option<u64>) {
    stats.mem_total_bytes = total;
    stats.mem_free_bytes = free;
    stats.mem_used_bytes = match (total, free) {
        (Some(t), Some(f)) => Some(t.saturating_sub(f)),
        _ => None,
    };
}

#[cfg(target_os = "macos")]
fn collect_cpu(stats: &mut SystemStats) {
    if let Some(out) = run_cmd("top", &["-l", "1", "-n", "0", "-s", "0"]) {
        for line in out.lines() {
            if let Some(rest) = line.trim().strip_prefix("CPU usage:") {
                let mut user = None;
                let mut sys = None;
                for part in rest.split(',') {
                    let mut it = part.split_whitespace();
                    if let (Some(num), Some(kind)) = (it.next(), it.next())
                        && let Ok(v) = num.trim_end_matches('%').parse::<f32>()
                    {
                        if kind == "user" {
                            user = Some(v);
                        } else if kind == "sys" {
                            sys = Some(v);
                        }
                    }
                }
                if let (Some(u), Some(s)) = (user, sys) {
                    stats.cpu_percent = Some((u + s).clamp(0.0, 100.0));
                    return;
                }
            }
        }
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

    #[test]
    fn tree_usage_sums_descendants_and_formats_stats() {
        let procs = vec![
            ProcSample {
                pid: 10,
                ppid: 1,
                cpu_percent: 5.0,
                rss_bytes: 1024 * 1024,
            },
            ProcSample {
                pid: 11,
                ppid: 10,
                cpu_percent: 7.5,
                rss_bytes: 2 * 1024 * 1024,
            },
            ProcSample {
                pid: 12,
                ppid: 11,
                cpu_percent: 1.0,
                rss_bytes: 512 * 1024,
            },
            ProcSample {
                pid: 20,
                ppid: 1,
                cpu_percent: 50.0,
                rss_bytes: 8 * 1024 * 1024,
            },
        ];
        let (cpu, rss) = tree_usage(&procs, 10);
        assert!((cpu - 13.5).abs() < 0.01);
        assert_eq!(rss, 3 * 1024 * 1024 + 512 * 1024);
        assert_eq!(tree_usage(&procs, 0), (0.0, 0));
        let stats = SystemStats {
            cpu_percent: Some(12.4),
            mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
            mem_free_bytes: Some(4 * 1024 * 1024 * 1024),
            mem_used_bytes: Some(12 * 1024 * 1024 * 1024),
            gpu_percent: Some(33.0),
            gpu_name: Some("GPU".into()),
            processes: Vec::new(),
        };
        let line = format_stats_line(&stats);
        assert!(line.contains("CPU 12%"), "{line}");
        assert!(line.contains("RAM 12.0G/16.0G (free 4.0G)"), "{line}");
        assert!(line.contains("GPU 33%"), "{line}");
    }
}

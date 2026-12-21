#![cfg_attr(test, allow(dead_code))]
//! Lightweight cross-platform system and process stats for the top bar and
//! the Deployed Tasks manager. Best-effort: any unavailable source becomes
//! None/empty instead of failing.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

/// Run a helper command with a hard timeout so a stuck child can never hold
/// `sys_stats_pending` forever or leak a worker thread.
fn run_cmd(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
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
